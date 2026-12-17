//! Host-neutral telemetry records and storage port. No SDK, transport or business scope.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySpan {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub name: String,
    pub started_at: i64,
    pub ended_at: i64,
    pub status_code: i32,
    pub attributes: BTreeMap<String, String>,
    pub events: Vec<TelemetrySpanEvent>,
    pub links: Vec<TelemetrySpanLink>,
    /// Original OTLP span, resource and instrumentation scope, including events and links.
    pub data: serde_json::Value,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryTrace {
    pub trace_id: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub status_code: i32,
    pub attributes: BTreeMap<String, String>,
    pub abandoned: bool,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryMetricPoint {
    pub point_id: String,
    pub name: String,
    pub description: String,
    pub unit: String,
    pub kind: String,
    pub temporality: i32,
    pub monotonic: bool,
    pub timestamp: i64,
    pub resource: BTreeMap<String, String>,
    pub scope: String,
    pub data: serde_json::Value,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TelemetrySpanEvent {
    pub name: String,
    pub timestamp: i64,
    pub attributes: BTreeMap<String, String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TelemetrySpanLink {
    pub trace_id: String,
    pub span_id: String,
}
#[derive(Clone, Debug, Default)]
pub struct TelemetryTraceFilter {
    pub trace_id: Option<String>,
    pub attributes: BTreeMap<String, String>,
}
/// Match each attribute in either the resource or the OTLP point attribute list.
#[derive(Clone, Debug, Default)]
pub struct TelemetryMetricFilter {
    pub name: Option<String>,
    pub attributes: BTreeMap<String, String>,
}
impl From<Option<String>> for TelemetryMetricFilter {
    fn from(name: Option<String>) -> Self {
        Self {
            name,
            ..Default::default()
        }
    }
}
/// Generic trace predicates. Hosts supply their classification semantics.
#[derive(Clone, Debug)]
pub enum TelemetryTracePredicate {
    Attribute { key: String, value: String },
    StatusCode(i32),
    HasEnded(bool),
    Abandoned(bool),
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
}
#[derive(Clone, Debug)]
pub struct TelemetryBucketQuery {
    pub start: i64,
    pub end: i64,
    pub width_ms: i64,
}
/// Precomputed counters of one trace or of one execution root span.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryRollup {
    pub span_count: usize,
    pub error_count: usize,
    pub model_count: usize,
    pub tool_count: usize,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// Structured, host-neutral record query. Attribute names are supplied by the
/// host; the storage adapter owns the SQL, indexes and keyword matching.
#[derive(Clone, Debug, Default)]
pub struct TelemetryRecordQuery {
    pub trace_id: Option<String>,
    /// Attribute equalities on the record (trace attributes for traces, span
    /// attributes for spans). AND-ed.
    pub attributes: Vec<(String, String)>,
    /// `(attribute, values)`: the attribute, or the empty string when absent,
    /// must not equal any value.
    pub excluded: Vec<(String, Vec<String>)>,
    /// Structured predicate over attributes, status, completion and abandonment.
    pub predicate: Option<TelemetryTracePredicate>,
    /// Case-insensitive substring of the trace id or any attribute value.
    pub keyword: Option<String>,
    /// OR-ed alternatives to `keyword`, each matched case-insensitively against
    /// attribute values only (hosts use them for localized display names).
    pub keyword_aliases: Vec<String>,
    /// The trace contains this span, or an execution root that contains it.
    pub contains_span: Option<String>,
    pub sorts: Vec<TelemetryRecordSort>,
    pub offset: usize,
    pub limit: usize,
    /// Reference time used for the duration of unfinished records.
    pub now: i64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelemetryRecordSort {
    /// `true` sorts descending.
    StartedAt(bool),
    Duration(bool),
    SpanCount(bool),
    /// Input plus output tokens.
    Tokens(bool),
    Errors(bool),
}
/// A trace with its execution root span and precomputed counters.
#[derive(Clone, Debug)]
pub struct TelemetryTraceRecord {
    pub trace: TelemetryTrace,
    pub root_span: Option<TelemetrySpan>,
    pub rollup: TelemetryRollup,
}
/// An execution root span with its precomputed counters.
#[derive(Clone, Debug)]
pub struct TelemetrySpanRecord {
    pub span: TelemetrySpan,
    pub rollup: TelemetryRollup,
}
/// Selects execution roots: spans named in `names`, except a span named `root`
/// whose parent span is named `parent` for each `(root, parent)` pair in
/// `excluded_parents` (nested roots of the same trace).
#[derive(Clone, Debug, Default)]
pub struct TelemetryRootSpanSelector {
    pub names: Vec<String>,
    pub excluded_parents: Vec<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct TelemetryTraceStatistics {
    pub total: usize,
    pub classified: BTreeMap<String, usize>,
    pub average_duration_ms: f64,
    pub p95_duration_ms: f64,
    pub buckets: Vec<TelemetryTraceBucket>,
}
#[derive(Clone, Debug)]
pub struct TelemetryTraceBucket {
    pub started_at: i64,
    pub total: usize,
    pub classified: BTreeMap<String, usize>,
}
#[derive(Clone, Debug)]
pub struct TelemetryPage<T> {
    pub total: usize,
    pub records: Vec<T>,
}
#[derive(Clone, Debug)]
pub struct TelemetryRetention {
    pub trace_max_age: Duration,
    pub metric_max_age: Duration,
    pub max_completed_traces: Option<usize>,
    pub max_bytes: Option<u64>,
}
impl TelemetryRetention {
    pub fn validate(&self) -> Result<(), TelemetryError> {
        if self.trace_max_age.as_millis() == 0
            || self.metric_max_age.as_millis() == 0
            || self.trace_max_age.as_millis() > i64::MAX as u128
            || self.metric_max_age.as_millis() > i64::MAX as u128
            || self.max_completed_traces == Some(0)
            || self.max_bytes == Some(0)
        {
            return Err(TelemetryError::Invalid("invalid retention policy".into()));
        }
        Ok(())
    }
}
fn unsupported(operation: &str) -> TelemetryError {
    TelemetryError::Storage(format!(
        "{operation} is not supported by this telemetry store"
    ))
}
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("invalid telemetry: {0}")]
    Invalid(String),
    #[error("telemetry storage: {0}")]
    Storage(String),
}
#[async_trait]
pub trait TelemetryStore: Send + Sync {
    /// Permanently remove all persisted telemetry, including derived indexes and rollups.
    async fn clear(&self) -> Result<(), TelemetryError>;
    async fn register_trace(&self, trace: TelemetryTrace) -> Result<(), TelemetryError>;
    async fn write_spans(&self, spans: Vec<TelemetrySpan>) -> Result<(), TelemetryError>;
    async fn write_metrics(&self, points: Vec<TelemetryMetricPoint>) -> Result<(), TelemetryError>;
    async fn query_traces(
        &self,
        filter: TelemetryTraceFilter,
        offset: usize,
        limit: usize,
    ) -> Result<TelemetryPage<TelemetryTrace>, TelemetryError>;
    /// Bounded batch read. Ordering is trace id, start timestamp, span id; missing traces contribute no rows.
    async fn query_spans(
        &self,
        trace_ids: Vec<String>,
        offset: usize,
        limit: usize,
    ) -> Result<TelemetryPage<TelemetrySpan>, TelemetryError>;
    /// Aggregate in storage without materializing every trace in the caller.
    async fn aggregate_traces(
        &self,
        filter: TelemetryTraceFilter,
        classifications: BTreeMap<String, TelemetryTracePredicate>,
        buckets: Option<TelemetryBucketQuery>,
    ) -> Result<TelemetryTraceStatistics, TelemetryError>;
    async fn spans(&self, trace_id: String) -> Result<Vec<TelemetrySpan>, TelemetryError>;
    /// Up to 128 attributes in a single query.
    /// Sum requested numeric span attributes; the caller supplies semantic attribute names.
    async fn sum_span_attributes(
        &self,
        filter: TelemetryTraceFilter,
        span_name: String,
        attributes: Vec<String>,
    ) -> Result<BTreeMap<String, u64>, TelemetryError>;
    async fn metric_points(
        &self,
        filter: TelemetryMetricFilter,
        offset: usize,
        limit: usize,
    ) -> Result<TelemetryPage<TelemetryMetricPoint>, TelemetryError>;
    /// Count metric points whose resource or point attributes match the given key and value.
    async fn count_metric_points_by_attribute(
        &self,
        attribute: String,
        value: String,
    ) -> Result<usize, TelemetryError>;
    async fn latest_metric(
        &self,
        name: String,
        resource: BTreeMap<String, String>,
    ) -> Result<Option<TelemetryMetricPoint>, TelemetryError>;
    /// Page traces matching `query`, each with its execution root span: the
    /// first span whose name starts with `root_prefix`, else the parentless
    /// span. Counters come from the trace rollup.
    async fn query_trace_records(
        &self,
        _query: TelemetryRecordQuery,
        _root_prefix: Option<&str>,
    ) -> Result<TelemetryPage<TelemetryTraceRecord>, TelemetryError> {
        Err(unsupported("query_trace_records"))
    }
    /// Page execution root spans selected by `selector` and matching `query`,
    /// each with the rollup of the span subtree.
    async fn query_root_spans(
        &self,
        _selector: TelemetryRootSpanSelector,
        _query: TelemetryRecordQuery,
    ) -> Result<TelemetryPage<TelemetrySpanRecord>, TelemetryError> {
        Err(unsupported("query_root_spans"))
    }
    /// Distinct non-empty values of one span attribute on execution roots.
    async fn distinct_span_attributes(
        &self,
        _selector: TelemetryRootSpanSelector,
        _attribute: &str,
        _query: TelemetryRecordQuery,
    ) -> Result<Vec<String>, TelemetryError> {
        Err(unsupported("distinct_span_attributes"))
    }
    /// Parent chain of one span from the span itself up to the trace root.
    /// Lets hosts backtrack from a leaf to the execution that contains it.
    async fn ancestor_spans(
        &self,
        trace_id: &str,
        span_id: &str,
    ) -> Result<Vec<TelemetrySpan>, TelemetryError> {
        let spans = self.spans(trace_id.to_owned()).await?;
        let mut chain = Vec::new();
        let mut current = span_id.to_owned();
        let mut seen = std::collections::HashSet::new();
        while let Some(span) = spans
            .iter()
            .find(|span| span.span_id == current)
            .filter(|_| seen.insert(current.clone()))
        {
            chain.push(span.clone());
            match &span.parent_span_id {
                Some(parent) => current = parent.clone(),
                None => break,
            }
        }
        Ok(chain)
    }
    /// Execution root spans of several traces keyed by trace id, preferring
    /// the first span whose name starts with `root_prefix` over a parentless one.
    async fn root_spans(
        &self,
        trace_ids: Vec<String>,
        root_prefix: Option<&str>,
    ) -> Result<BTreeMap<String, TelemetrySpan>, TelemetryError> {
        let mut roots = BTreeMap::new();
        for trace_id in trace_ids {
            if let Some(root) = self
                .trace_root_span(&trace_id, root_prefix)
                .await?
                .filter(|_| !roots.contains_key(&trace_id))
            {
                roots.insert(trace_id, root);
            }
        }
        Ok(roots)
    }
    /// Execution root span of one trace.
    async fn trace_root_span(
        &self,
        trace_id: &str,
        root_prefix: Option<&str>,
    ) -> Result<Option<TelemetrySpan>, TelemetryError> {
        let spans = self.spans(trace_id.to_owned()).await?;
        let score = |span: &TelemetrySpan| {
            let preferred = root_prefix.is_some_and(|prefix| span.name.starts_with(prefix));
            (!preferred, span.parent_span_id.is_some(), span.started_at)
        };
        Ok(spans
            .into_iter()
            .filter(|span| {
                span.parent_span_id.is_none()
                    || root_prefix.is_some_and(|p| span.name.starts_with(p))
            })
            .min_by_key(score))
    }
    async fn cleanup(&self) -> Result<(), TelemetryError>;
    /// Run a bounded cleanup slice. Returns `true` if more cleanup work remains immediately.
    async fn cleanup_step(&self) -> Result<bool, TelemetryError> {
        self.cleanup().await?;
        Ok(false)
    }
    /// Optional notifier triggered when telemetry disk usage exceeds limits or retention changes.
    fn cleanup_notifier(&self) -> Option<Arc<tokio::sync::Notify>> {
        None
    }
    async fn set_retention(&self, _retention: TelemetryRetention) -> Result<(), TelemetryError> {
        Ok(())
    }
}
#[derive(Clone)]
pub struct TelemetryStoreService(pub Arc<dyn TelemetryStore>);

/// Host supplied endpoint and authorization for a telemetry collector plugin.
#[derive(Clone)]
pub struct TelemetryCollectorEndpoint {
    pub endpoint: String,
    pub authorization: String,
}
