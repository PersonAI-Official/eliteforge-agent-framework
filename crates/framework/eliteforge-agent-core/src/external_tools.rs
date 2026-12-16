//! Native external observations share one tool identity across lifecycle updates.
use crate::{HistoryStatus, HistoryToolInvocation, RunContext, ToolError};
use serde_json::Value;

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
}

#[derive(Clone)]
pub struct ReferencedFile {
    pub name: String,
    pub bytes: Vec<u8>,
    pub reference: serde_json::Value,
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
