//! Attribute-indexed queries. Every predicate, sort and join uses scalar
//! columns or the attribute index tables; keyword matching is `instr` over
//! bound parameters, never a JSON function.
use super::*;
use crate::runs::FromRow;
use rusqlite::{OptionalExtension, types::Value};
use std::collections::BTreeMap;

pub(super) fn bind(values: &mut Vec<Value>, value: impl Into<Value>) -> String {
    values.push(value.into());
    format!("?{}", values.len())
}
pub(super) fn valid(limit: usize) -> Result<(), TelemetryError> {
    if !(1..=50_000).contains(&limit) {
        return Err(TelemetryError::Invalid(
            "page limit must be 1..50000".into(),
        ));
    }
    Ok(())
}
fn offset_of(offset: usize) -> Result<i64, TelemetryError> {
    i64::try_from(offset)
        .map_err(|_| TelemetryError::Invalid("offset exceeds storage range".into()))
}
pub(super) fn snapshot(
    c: &mut Connection,
) -> rusqlite::Result<crate::database::RequiredTransaction<'_>> {
    Ok(if c.is_autocommit() {
        crate::database::RequiredTransaction::Owned(
            c.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?,
        )
    } else {
        crate::database::RequiredTransaction::Joined(c)
    })
}
const TRACE_COLUMNS: &str = "trace_id,started_at,ended_at,status_code,attributes_json,abandoned";
const ROLLUP_COLUMNS: &str = "COALESCE(r.span_count,0),COALESCE(r.error_count,0),COALESCE(r.model_count,0),COALESCE(r.tool_count,0),COALESCE(r.input_tokens,0),COALESCE(r.cached_input_tokens,0),COALESCE(r.output_tokens,0)";
/// `TRACE_COLUMNS`: one trace without counters.
struct TraceRow(pub TelemetryTrace);
impl FromRow for TraceRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self(trace(row)?))
    }
}
/// `TRACE_COLUMNS` followed by `ROLLUP_COLUMNS`.
struct TraceRecordRow(pub TelemetryTrace, pub TelemetryRollup);
impl FromRow for TraceRecordRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self(trace(row)?, rollup(row, 6)?))
    }
}
fn trace(row: &rusqlite::Row<'_>) -> rusqlite::Result<TelemetryTrace> {
    let attributes: String = row.get(4)?;
    Ok(TelemetryTrace {
        trace_id: row.get(0)?,
        started_at: row.get(1)?,
        ended_at: row.get(2)?,
        status_code: row.get(3)?,
        attributes: decode(attributes)?,
        abandoned: row.get::<_, i64>(5)? != 0,
    })
}
struct SpanRecordRow(pub TelemetrySpan, pub TelemetryRollup);
impl FromRow for SpanRecordRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let mut span: TelemetrySpan = decode(row.get(7)?)?;
        span.trace_id = row.get(0)?;
        span.span_id = row.get(1)?;
        span.parent_span_id = row.get(2)?;
        span.name = row.get(3)?;
        span.started_at = row.get(4)?;
        span.ended_at = row.get(5)?;
        span.status_code = row.get(6)?;
        Ok(Self(span, rollup(row, 8)?))
    }
}
fn rollup(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<TelemetryRollup> {
    fn us(value: i64) -> rusqlite::Result<usize> {
        usize::try_from(value.max(0)).map_err(|_| rusqlite::Error::InvalidQuery)
    }
    Ok(TelemetryRollup {
        span_count: us(row.get(start)?)?,
        error_count: us(row.get(start + 1)?)?,
        model_count: us(row.get(start + 2)?)?,
        tool_count: us(row.get(start + 3)?)?,
        input_tokens: row.get::<_, i64>(start + 4)?.max(0) as u64,
        cached_input_tokens: row.get::<_, i64>(start + 5)?.max(0) as u64,
        output_tokens: row.get::<_, i64>(start + 6)?.max(0) as u64,
    })
}

// ---------------------------------------------------------------------------
// Record query builder
// ---------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Trace,
    Span,
}
struct Selection {
    cte: Option<String>,
    from: &'static str,
    /// Record predicates; `args[..condition_args]` bind them.
    conditions: String,
    condition_args: usize,
    /// Sort keys followed by the record identity; the remaining args bind them.
    order: String,
    args: Vec<Value>,
}
fn list(values: &mut Vec<Value>, items: &[String]) -> String {
    items
        .iter()
        .map(|v| bind(values, v.clone()))
        .collect::<Vec<_>>()
        .join(",")
}
/// Equality on the record's attribute index.
fn equals(values: &mut Vec<Value>, scope: Scope, key: &str, value: &str) -> String {
    match scope {
        Scope::Trace => format!(
            "EXISTS(SELECT 1 FROM ef_telemetry_trace_attrs a WHERE a.trace_id=t.trace_id AND a.attribute={} AND a.value={})",
            bind(values, key.to_owned()),
            bind(values, value.to_owned())
        ),
        Scope::Span => format!(
            "EXISTS(SELECT 1 FROM ef_telemetry_span_attrs a WHERE a.trace_id=s.trace_id AND a.span_id=s.span_id AND a.attribute={} AND a.value_text={})",
            bind(values, key.to_owned()),
            bind(values, value.to_owned())
        ),
    }
}
fn substring(values: &mut Vec<Value>, scope: Scope, needle: &str) -> String {
    let needle = bind(values, needle.to_owned());
    match scope {
        Scope::Trace => format!(
            "EXISTS(SELECT 1 FROM ef_telemetry_trace_attrs a WHERE a.trace_id=t.trace_id AND instr(lower(a.value),lower({needle}))>0)"
        ),
        Scope::Span => format!(
            "EXISTS(SELECT 1 FROM ef_telemetry_span_attrs a WHERE a.trace_id=s.trace_id AND a.span_id=s.span_id AND instr(lower(a.value_text),lower({needle}))>0)"
        ),
    }
}
fn predicate(
    p: TelemetryTracePredicate,
    scope: Scope,
    args: &mut Vec<Value>,
    depth: usize,
) -> Result<String, TelemetryError> {
    if depth > 16 || args.len() > 512 {
        return Err(TelemetryError::Invalid(
            "classification is too complex".into(),
        ));
    }
    Ok(match p {
        TelemetryTracePredicate::Attribute { key, value } => equals(args, scope, &key, &value),
        TelemetryTracePredicate::StatusCode(code) => {
            format!("{}.status_code={}", alias(scope), bind(args, code))
        }
        TelemetryTracePredicate::HasEnded(true) => "t.ended_at IS NOT NULL".into(),
        TelemetryTracePredicate::HasEnded(false) => "t.ended_at IS NULL".into(),
        TelemetryTracePredicate::Abandoned(value) => {
            format!("t.abandoned={}", bind(args, i32::from(value)))
        }
        TelemetryTracePredicate::Not(inner) => {
            format!("NOT ({})", predicate(*inner, scope, args, depth + 1)?)
        }
        TelemetryTracePredicate::All(parts) if parts.is_empty() => "1".into(),
        TelemetryTracePredicate::Any(parts) if parts.is_empty() => "0".into(),
        TelemetryTracePredicate::All(parts) => join(parts, scope, args, depth, " AND ")?,
        TelemetryTracePredicate::Any(parts) => join(parts, scope, args, depth, " OR ")?,
    })
}
fn join(
    parts: Vec<TelemetryTracePredicate>,
    scope: Scope,
    args: &mut Vec<Value>,
    depth: usize,
    separator: &str,
) -> Result<String, TelemetryError> {
    parts
        .into_iter()
        .map(|part| predicate(part, scope, args, depth + 1).map(|sql| format!("({sql})")))
        .collect::<Result<Vec<_>, _>>()
        .map(|parts| parts.join(separator))
}
fn alias(scope: Scope) -> &'static str {
    match scope {
        Scope::Trace => "t",
        Scope::Span => "s",
    }
}
/// `leading` binds selector predicates before the record predicates and sort
/// keys, so placeholder numbers stay in binding order.
fn selection(
    query: &TelemetryRecordQuery,
    scope: Scope,
    leading: Option<(String, Vec<Value>)>,
) -> Result<Selection, TelemetryError> {
    let mut args = leading
        .as_ref()
        .map(|(_, args)| args.clone())
        .unwrap_or_default();
    let mut filter: Vec<String> = leading
        .map(|(condition, _)| vec![condition])
        .unwrap_or_default();
    let mut cte = None;
    if let Some(trace_id) = &query.trace_id {
        filter.push(format!("t.trace_id={}", bind(&mut args, trace_id.clone())));
    }
    for (key, value) in &query.attributes {
        filter.push(equals(&mut args, scope, key, value));
    }
    for (key, values) in &query.excluded {
        // Nothing to exclude: an empty list would render an invalid `NOT IN ()`.
        if values.is_empty() {
            continue;
        }
        let current = match scope {
            Scope::Trace => "(SELECT a.value FROM ef_telemetry_trace_attrs a WHERE a.trace_id=t.trace_id AND a.attribute=".to_owned(),
            Scope::Span => "(SELECT a.value_text FROM ef_telemetry_span_attrs a WHERE a.trace_id=s.trace_id AND a.span_id=s.span_id AND a.attribute=".to_owned(),
        };
        let key = bind(&mut args, key.clone());
        let values = list(&mut args, values);
        filter.push(format!("COALESCE({current}{key}),'') NOT IN ({values})"));
    }
    if let Some(p) = &query.predicate {
        filter.push(format!("({})", predicate(p.clone(), scope, &mut args, 0)?));
    }
    let keyword = query.keyword.as_ref().is_some_and(|k| !k.is_empty())
        || query.keyword_aliases.iter().any(|k| !k.is_empty());
    if keyword {
        let mut alternatives = Vec::new();
        if let Some(keyword) = &query.keyword {
            // The keyword matches the trace id or any attribute value; aliases
            // match attribute values only.
            alternatives.push(format!(
                "instr(lower(t.trace_id),lower({}))>0",
                bind(&mut args, keyword.clone())
            ));
            alternatives.push(substring(&mut args, scope, keyword));
        }
        for alias_value in &query.keyword_aliases {
            alternatives.push(substring(&mut args, scope, alias_value));
        }
        filter.push(format!("({})", alternatives.join(" OR ")));
    }
    if let Some(span) = &query.contains_span {
        match scope {
            Scope::Trace => filter.push(format!(
                "EXISTS(SELECT 1 FROM ef_telemetry_spans c WHERE c.trace_id=t.trace_id AND c.span_id={})",
                bind(&mut args, span.clone())
            )),
            // An execution root contains the span when it is the span or one of
            // its ancestors; a recursive walk over parent_span_id is plain SQL.
            Scope::Span => {
                let span = bind(&mut args, span.clone());
                cte = Some(format!(
                    "WITH RECURSIVE anc(trace_id,span_id,depth) AS (
                        SELECT trace_id,span_id,0 FROM ef_telemetry_spans WHERE span_id={span}
                        UNION SELECT p.trace_id,p.parent_span_id,anc.depth+1 FROM ef_telemetry_spans p
                          JOIN anc ON p.span_id=anc.span_id AND p.trace_id=anc.trace_id
                          WHERE p.parent_span_id IS NOT NULL AND anc.depth<256
                    )"
                ));
                filter.push("EXISTS(SELECT 1 FROM anc WHERE anc.trace_id=s.trace_id AND anc.span_id=s.span_id)".into());
            }
        }
    }
    let (from, start, end) = match scope {
        Scope::Trace => (
            "ef_telemetry_traces t LEFT JOIN ef_telemetry_trace_rollups r ON r.trace_id=t.trace_id",
            "t.started_at",
            "t.ended_at",
        ),
        Scope::Span => (
            "ef_telemetry_spans s JOIN ef_telemetry_traces t ON t.trace_id=s.trace_id LEFT JOIN ef_telemetry_span_rollups r ON r.trace_id=s.trace_id AND r.span_id=s.span_id",
            "s.started_at",
            "s.ended_at",
        ),
    };
    // Stable paging: the sort keys are followed by the record identity.
    let condition_args = args.len();
    let mut order = Vec::new();
    for sort in &query.sorts {
        let (key, descending) = match sort {
            TelemetryRecordSort::StartedAt(descending) => (start.to_owned(), *descending),
            TelemetryRecordSort::Duration(descending) => (
                format!("COALESCE({end},{}) - {start}", bind(&mut args, query.now)),
                *descending,
            ),
            TelemetryRecordSort::SpanCount(descending) => {
                ("COALESCE(r.span_count,0)".into(), *descending)
            }
            TelemetryRecordSort::Tokens(descending) => (
                "COALESCE(r.input_tokens,0)+COALESCE(r.output_tokens,0)".into(),
                *descending,
            ),
            TelemetryRecordSort::Errors(descending) => {
                ("COALESCE(r.error_count,0)".into(), *descending)
            }
        };
        order.push(format!("{key} {}", if descending { "DESC" } else { "ASC" }));
    }
    order.push("t.trace_id".into());
    if scope == Scope::Span {
        order.push("s.span_id".into());
    }
    let conditions = if filter.is_empty() {
        "1=1".to_owned()
    } else {
        filter.join(" AND ")
    };
    Ok(Selection {
        cte,
        from,
        conditions,
        condition_args,
        order: order.join(","),
        args,
    })
}

/// Execution root of one trace: prefer the first span whose name starts with
/// `root_prefix`, else the parentless span; earliest start wins ties.
pub(super) fn root_of<'a>(
    spans: impl IntoIterator<Item = &'a TelemetrySpan>,
    root_prefix: Option<&str>,
) -> Option<TelemetrySpan> {
    let score = |span: &TelemetrySpan| {
        let preferred = root_prefix.is_some_and(|prefix| span.name.starts_with(prefix));
        (!preferred, span.parent_span_id.is_some(), span.started_at)
    };
    spans
        .into_iter()
        .filter(|span| {
            span.parent_span_id.is_none() || root_prefix.is_some_and(|p| span.name.starts_with(p))
        })
        .min_by_key(|span| score(span))
        .cloned()
}
/// Roots of several traces from one ordered span read, keyed by trace id.
pub(super) fn roots_of(
    connection: &Connection,
    trace_ids: &[String],
    root_prefix: Option<&str>,
) -> Result<BTreeMap<String, TelemetrySpan>, TelemetryError> {
    let unique: Vec<String> = {
        let mut seen = std::collections::HashSet::new();
        trace_ids
            .iter()
            .filter(|id| seen.insert((*id).clone()))
            .cloned()
            .collect()
    };
    if unique.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut statement = connection
        .prepare(&format!(
            "SELECT {SPAN_COLUMNS} FROM ef_telemetry_spans WHERE trace_id IN ({}) ORDER BY trace_id,started_at,span_id",
            crate::schema::placeholders(unique.len())
        ))
        .map_err(error)?;
    let rows = statement
        .query_map(params_from_iter(unique.iter().cloned()), SpanRow::from_row)
        .map_err(error)?;
    let mut spans: BTreeMap<String, Vec<TelemetrySpan>> = BTreeMap::new();
    for row in rows {
        let span = row.map_err(error)?.0;
        spans.entry(span.trace_id.clone()).or_default().push(span);
    }
    Ok(unique
        .into_iter()
        .filter_map(|id| Some((id.clone(), root_of(spans.remove(&id)?.iter(), root_prefix)?)))
        .collect())
}

// ---------------------------------------------------------------------------
// Trace filters (TelemetryTraceFilter)
// ---------------------------------------------------------------------------
fn trace_filter(f: TelemetryTraceFilter, values: &mut Vec<Value>) -> String {
    let mut sql = Vec::new();
    if let Some(id) = f.trace_id {
        sql.push(format!("t.trace_id={}", bind(values, id)));
    }
    for (key, value) in f.attributes {
        sql.push(equals(values, Scope::Trace, &key, &value));
    }
    if sql.is_empty() {
        "1=1".into()
    } else {
        sql.join(" AND ")
    }
}
pub(super) async fn traces(
    store: &SqliteTelemetryStore,
    f: TelemetryTraceFilter,
    offset: usize,
    limit: usize,
) -> Result<TelemetryPage<TelemetryTrace>, TelemetryError> {
    valid(limit)?;
    let mut args = Vec::new();
    let filter = trace_filter(f, &mut args);
    let offset = offset_of(offset)?;
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let tx = snapshot(c)?;
        let total = tx.query_row(&format!("SELECT count(*) FROM ef_telemetry_traces t WHERE {filter}"), params_from_iter(&args), |r| r.get(0))?;
        let limit = bind(&mut args, limit as i64);
        let offset = bind(&mut args, offset);
        let records = {
            let mut q = tx.prepare(&format!("SELECT {TRACE_COLUMNS} FROM ef_telemetry_traces t WHERE {filter} ORDER BY started_at DESC,trace_id DESC LIMIT {limit} OFFSET {offset}"))?;
            q.query_map(params_from_iter(args), TraceRow::from_row)?.map(|r| r.map(|row| row.0)).collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(TelemetryPage { total, records })
    }).await.map_err(error)
}
pub(super) async fn spans(
    store: &SqliteTelemetryStore,
    id: String,
) -> Result<Vec<TelemetrySpan>, TelemetryError> {
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let mut q = c.prepare(&format!("SELECT {SPAN_COLUMNS} FROM ef_telemetry_spans WHERE trace_id=?1 ORDER BY started_at,span_id"))?;
        q.query_map([id], SpanRow::from_row)?.map(|r| r.map(|s| s.0)).collect()
    }).await.map_err(error)
}
pub(super) async fn span_page(
    store: &SqliteTelemetryStore,
    ids: Vec<String>,
    offset: usize,
    limit: usize,
) -> Result<TelemetryPage<TelemetrySpan>, TelemetryError> {
    valid(limit)?;
    let unique: Vec<String> = ids
        .iter()
        .cloned()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let offset = offset_of(offset)?;
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let tx = snapshot(c)?;
        let placeholders = crate::schema::placeholders(unique.len());
        let total = tx.query_row(&format!("SELECT count(*) FROM ef_telemetry_spans WHERE trace_id IN ({placeholders})"), params_from_iter(unique.iter().cloned()), |r| r.get(0))?;
        let records = {
            let mut q = tx.prepare(&format!("SELECT {SPAN_COLUMNS} FROM ef_telemetry_spans WHERE trace_id IN ({placeholders}) ORDER BY trace_id,started_at,span_id LIMIT ?{} OFFSET ?{}", unique.len() + 1, unique.len() + 2))?;
            q.query_map(params_from_iter(unique.iter().cloned().map(Value::Text).chain([Value::Integer(limit as i64), Value::Integer(offset)])), SpanRow::from_row)?.map(|r| r.map(|s| s.0)).collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(TelemetryPage { total, records })
    }).await.map_err(error)
}
pub(super) async fn sums(
    store: &SqliteTelemetryStore,
    f: TelemetryTraceFilter,
    name: String,
    attrs: Vec<String>,
) -> Result<BTreeMap<String, u64>, TelemetryError> {
    if attrs.len() > 128 {
        return Err(TelemetryError::Invalid(
            "at most 128 aggregate attributes".into(),
        ));
    }
    if attrs.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut args = Vec::new();
    let filter = trace_filter(f, &mut args);
    let name = bind(&mut args, name);
    let requested = list(&mut args, &attrs);
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let sql = format!("SELECT a.attribute,SUM(a.value_num) FROM ef_telemetry_span_attrs a WHERE a.name={name} AND a.attribute IN ({requested}) AND a.trace_id IN (SELECT t.trace_id FROM ef_telemetry_traces t WHERE {filter}) GROUP BY a.attribute");
        let mut out = attrs.into_iter().map(|key| (key, 0)).collect::<BTreeMap<_, _>>();
        let mut q = c.prepare(&sql)?;
        let rows = q.query_map(params_from_iter(args), |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?)))?;
        for row in rows {
            let (key, value) = row?;
            out.insert(key, value.unwrap_or(0.0).max(0.) as u64);
        }
        Ok(out)
    }).await.map_err(error)
}

// ---------------------------------------------------------------------------
// Metric points
// ---------------------------------------------------------------------------
fn metric_selection(f: TelemetryMetricFilter, args: &mut Vec<Value>) -> String {
    let mut sql = Vec::new();
    if let Some(name) = f.name {
        sql.push(format!("p.name={}", bind(args, name)));
    }
    // Match each attribute in either the resource or the OTLP point attribute list.
    for (key, value) in f.attributes {
        let key = bind(args, key);
        let value = bind(args, value);
        sql.push(format!("EXISTS(SELECT 1 FROM ef_telemetry_metric_attrs a WHERE a.point_id=p.point_id AND a.attribute={key} AND a.value={value})"));
    }
    if sql.is_empty() {
        "1=1".into()
    } else {
        sql.join(" AND ")
    }
}
const POINT_DATA: &str = "SELECT p.data_json FROM ef_telemetry_metric_points p";
pub(super) async fn points(
    store: &SqliteTelemetryStore,
    f: TelemetryMetricFilter,
    offset: usize,
    limit: usize,
) -> Result<TelemetryPage<TelemetryMetricPoint>, TelemetryError> {
    valid(limit)?;
    let mut args = Vec::new();
    let filter = metric_selection(f, &mut args);
    let offset = offset_of(offset)?;
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let tx = snapshot(c)?;
        let total = tx.query_row(&format!("SELECT count(*) FROM ef_telemetry_metric_points p WHERE {filter}"), params_from_iter(&args), |r| r.get(0))?;
        let limit = bind(&mut args, limit as i64);
        let offset = bind(&mut args, offset);
        // Select ordered ids from the time index before loading JSON.
        let records = {
            let mut q = tx.prepare(&format!("WITH page AS MATERIALIZED (SELECT p.point_id,p.timestamp FROM ef_telemetry_metric_points p WHERE {filter} ORDER BY p.timestamp DESC,p.point_id DESC LIMIT {limit} OFFSET {offset}) SELECT p.data_json FROM page JOIN ef_telemetry_metric_points p ON p.point_id=page.point_id ORDER BY p.timestamp DESC,p.point_id DESC"))?;
            q.query_map(params_from_iter(args), |r| decode(r.get(0)?))?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(TelemetryPage { total, records })
    }).await.map_err(error)
}
pub(super) async fn count_points_by_attribute(
    store: &SqliteTelemetryStore,
    attribute: String,
    value: String,
) -> Result<usize, TelemetryError> {
    store
        .database
        .call_read(move |c| {
            c.query_row(
                "SELECT count(*) FROM ef_telemetry_metric_attrs WHERE attribute=?1 AND value=?2",
                params![attribute, value],
                |r| r.get(0),
            )
        })
        .await
        .map_err(error)
}
pub(super) async fn latest(
    store: &SqliteTelemetryStore,
    name: String,
    resource: BTreeMap<String, String>,
) -> Result<Option<TelemetryMetricPoint>, TelemetryError> {
    let mut args = Vec::new();
    let filter = metric_selection(
        TelemetryMetricFilter {
            name: Some(name),
            attributes: resource,
        },
        &mut args,
    );
    store
        .database
        .call_read(move |c| {
            c.query_row(
                &format!(
                    "{POINT_DATA} WHERE {filter} ORDER BY p.timestamp DESC,p.point_id DESC LIMIT 1"
                ),
                params_from_iter(args),
                |r| decode(r.get(0)?),
            )
            .optional()
        })
        .await
        .map_err(error)
}

// ---------------------------------------------------------------------------
// Record queries (TelemetryRecordQuery)
// ---------------------------------------------------------------------------
impl Selection {
    /// One statement: optional CTE, selected columns, predicates, order, paging.
    fn sql(&self, columns: &str, limit: i64, offset: i64) -> String {
        format!(
            "{}SELECT {columns} FROM {} WHERE {} ORDER BY {} LIMIT {limit} OFFSET {offset}",
            self.cte.as_deref().unwrap_or(""),
            self.from,
            self.conditions,
            self.order
        )
    }
}
pub(super) async fn trace_records(
    store: &SqliteTelemetryStore,
    query: TelemetryRecordQuery,
    root_prefix: Option<&str>,
) -> Result<TelemetryPage<TelemetryTraceRecord>, TelemetryError> {
    valid(query.limit)?;
    let selection = selection(&query, Scope::Trace, None)?;
    let offset = offset_of(query.offset)?;
    let root_prefix = root_prefix.map(str::to_owned);
    store
        .database
        .call_read(move |c| -> rusqlite::Result<_> {
            let tx = snapshot(c)?;
            let total = count(&tx, &selection)?;
            let page = {
                let columns = TRACE_COLUMNS
                    .split(',')
                    .map(|column| format!("t.{column}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let mut q = tx.prepare(&selection.sql(
                    &format!("{columns},{ROLLUP_COLUMNS}"),
                    query.limit as i64,
                    offset,
                ))?;
                q.query_map(params_from_iter(&selection.args), TraceRecordRow::from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let ids: Vec<String> = page.iter().map(|row| row.0.trace_id.clone()).collect();
            let roots = roots_of(&tx, &ids, root_prefix.as_deref())
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            tx.commit()?;
            Ok(TelemetryPage {
                total,
                records: page
                    .into_iter()
                    .map(|TraceRecordRow(trace, rollup)| TelemetryTraceRecord {
                        root_span: roots.get(&trace.trace_id).cloned(),
                        trace,
                        rollup,
                    })
                    .collect(),
            })
        })
        .await
        .map_err(error)
}
fn count(tx: &Connection, selection: &Selection) -> rusqlite::Result<usize> {
    let sql = format!(
        "{}SELECT count(*) FROM {} WHERE {}",
        selection.cte.as_deref().unwrap_or(""),
        selection.from,
        selection.conditions
    );
    tx.query_row(
        &sql,
        params_from_iter(selection.args[..selection.condition_args].iter().cloned()),
        |r| r.get(0),
    )
}
/// Execution roots named in `names`, minus every `(root, parent)` nested root.
fn root_selection(
    selector: &TelemetryRootSpanSelector,
    query: &TelemetryRecordQuery,
) -> Result<Selection, TelemetryError> {
    if selector.names.is_empty() {
        return Err(TelemetryError::Invalid(
            "root span selector requires names".into(),
        ));
    }
    let mut args = Vec::new();
    let names = list(&mut args, &selector.names);
    let mut conditions = vec![format!("s.name IN ({names})")];
    for (root, parent) in &selector.excluded_parents {
        let root = bind(&mut args, root.clone());
        let parent = bind(&mut args, parent.clone());
        // A span named `root` is a nested root, not an execution root, when its
        // parent span is named `parent`.
        conditions.push(format!(
            "NOT (s.name={root} AND EXISTS(SELECT 1 FROM ef_telemetry_spans p WHERE p.trace_id=s.trace_id AND p.span_id=s.parent_span_id AND p.name={parent}))"
        ));
    }
    selection(query, Scope::Span, Some((conditions.join(" AND "), args)))
}
pub(super) async fn root_spans(
    store: &SqliteTelemetryStore,
    selector: TelemetryRootSpanSelector,
    query: TelemetryRecordQuery,
) -> Result<TelemetryPage<TelemetrySpanRecord>, TelemetryError> {
    valid(query.limit)?;
    let selection = root_selection(&selector, &query)?;
    let offset = offset_of(query.offset)?;
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let tx = snapshot(c)?;
        let total = count(&tx, &selection)?;
        let records = {
            let columns = format!("s.trace_id,s.span_id,s.parent_span_id,s.name,s.started_at,s.ended_at,s.status_code,s.data_json,{ROLLUP_COLUMNS}");
            let mut q = tx.prepare(&selection.sql(&columns, query.limit as i64, offset))?;
            q.query_map(params_from_iter(&selection.args), SpanRecordRow::from_row)?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(TelemetryPage {
            total,
            records: records.into_iter().map(|SpanRecordRow(span, rollup)| TelemetrySpanRecord { span, rollup }).collect(),
        })
    }).await.map_err(error)
}
pub(super) async fn distinct_span_attributes(
    store: &SqliteTelemetryStore,
    selector: TelemetryRootSpanSelector,
    attribute: &str,
    query: TelemetryRecordQuery,
) -> Result<Vec<String>, TelemetryError> {
    let mut selection = root_selection(&selector, &query)?;
    // Values are distinct; no paging or sorting keys are needed.
    selection.args.truncate(selection.condition_args);
    let attribute = bind(&mut selection.args, attribute.to_owned());
    let sql = format!(
        "{}SELECT DISTINCT a.value_text FROM {} JOIN ef_telemetry_span_attrs a ON a.trace_id=s.trace_id AND a.span_id=s.span_id WHERE a.attribute={attribute} AND a.value_text<>'' AND {} ORDER BY a.value_text",
        selection.cte.as_deref().unwrap_or(""),
        selection.from,
        selection.conditions
    );
    store
        .database
        .call_read(move |c| -> rusqlite::Result<_> {
            let mut q = c.prepare(&sql)?;
            q.query_map(params_from_iter(selection.args), |r| r.get(0))?
                .collect()
        })
        .await
        .map_err(error)
}
/// Parent chain of one span from the span itself up to the trace root.
pub(super) async fn ancestor_spans(
    store: &SqliteTelemetryStore,
    trace_id: &str,
    span_id: &str,
) -> Result<Vec<TelemetrySpan>, TelemetryError> {
    let (trace_id, span_id) = (trace_id.to_owned(), span_id.to_owned());
    store.database.call_read(move |c| -> rusqlite::Result<_> {
        let mut q = c.prepare("WITH RECURSIVE up(span_id,depth) AS (
                SELECT ?2,0
                UNION SELECT p.parent_span_id,up.depth+1 FROM ef_telemetry_spans p JOIN up ON p.span_id=up.span_id
                  WHERE p.trace_id=?1 AND p.parent_span_id IS NOT NULL AND up.depth<256
            ) SELECT s.trace_id,s.span_id,s.parent_span_id,s.name,s.started_at,s.ended_at,s.status_code,s.data_json FROM up JOIN ef_telemetry_spans s ON s.trace_id=?1 AND s.span_id=up.span_id ORDER BY up.depth")?;
        q.query_map(params![trace_id, span_id], SpanRow::from_row)?.map(|r| r.map(|s| s.0)).collect()
    }).await.map_err(error)
}
pub(super) async fn root_spans_of(
    store: &SqliteTelemetryStore,
    trace_ids: Vec<String>,
    root_prefix: Option<&str>,
) -> Result<BTreeMap<String, TelemetrySpan>, TelemetryError> {
    let root_prefix = root_prefix.map(str::to_owned);
    store
        .database
        .call_read(move |c| roots_of(c, &trace_ids, root_prefix.as_deref()))
        .await
        .map_err(error)
}
