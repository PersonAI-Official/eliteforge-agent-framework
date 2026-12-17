//! Incremental list metrics. Placeholders retain child totals when parents arrive later.
use eliteforge_agent_core::TelemetrySpan;
use rusqlite::{Connection, OptionalExtension, params_from_iter, types::Value};
use std::sync::OnceLock;

const FIELDS: [&str; 7] = [
    "span_count",
    "error_count",
    "model_count",
    "tool_count",
    "input_tokens",
    "cached_input_tokens",
    "output_tokens",
];
type Counters = [i64; 7];

fn own(name: &str, status: i32, attrs: &std::collections::BTreeMap<String, String>) -> Counters {
    let error = attrs
        .get("agent.operation.active")
        .is_none_or(|v| v != "true")
        && match attrs.get("agent.operation.outcome").map(String::as_str) {
            Some(
                "unknown" | "cancelled" | "waiting" | "awaiting_input" | "interrupted"
                | "step_limit" | "tool_call_limit",
            ) => false,
            Some("error") => true,
            _ => status == 2,
        };
    let include = attrs
        .get("agent.telemetry.exclude_self")
        .is_none_or(|value| value != "true");
    let model = include && name == "agent.model";
    let token = |key: &str| {
        if model {
            attrs
                .get(key)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
                .min(i64::MAX as u64) as i64
        } else {
            0
        }
    };
    [
        i64::from(include),
        i64::from(include && error),
        i64::from(model),
        i64::from(include && name == "agent.tool"),
        token("gen_ai.usage.input_tokens"),
        token("gen_ai.usage.cached_input_tokens"),
        token("gen_ai.usage.output_tokens"),
    ]
}
fn columns() -> String {
    FIELDS.join(",")
}
fn own_columns() -> String {
    FIELDS.map(|f| format!("own_{f}")).join(",")
}
fn read(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<Counters> {
    let mut result = [0; 7];
    for (i, value) in result.iter_mut().enumerate() {
        *value = row.get(start + i)?;
    }
    Ok(result)
}
fn params(trace: &str, id: &str, values: Counters) -> Vec<Value> {
    let mut result = vec![Value::Text(trace.into()), Value::Text(id.into())];
    result.extend(values.into_iter().map(Value::Integer));
    result
}
struct Statements {
    trace: String,
    ancestors: String,
    previous: String,
    upsert: String,
}
fn statements() -> &'static Statements {
    static SQL: OnceLock<Statements> = OnceLock::new();
    SQL.get_or_init(|| {
        let columns=columns();
        let own_columns=own_columns();
        let increments=FIELDS.map(|f|format!("{f}={f}+excluded.{f}")).join(",");
        let updates=FIELDS.map(|f|format!("own_{f}=excluded.own_{f},{f}=excluded.{f}")).join(",");
        Statements {
            trace:format!("INSERT INTO ef_telemetry_trace_rollups(trace_id,{columns}) VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(trace_id) DO UPDATE SET {increments}"),
            ancestors:format!("WITH RECURSIVE ancestors(id,parent_id) AS (
                SELECT ?2,(SELECT parent_id FROM ef_telemetry_span_rollups WHERE trace_id=?1 AND span_id=?2)
                UNION SELECT r.span_id,r.parent_id FROM ef_telemetry_span_rollups r JOIN ancestors a ON r.span_id=a.parent_id WHERE r.trace_id=?1 AND r.span_id<>?10
            ) INSERT INTO ef_telemetry_span_rollups(trace_id,span_id,{columns}) SELECT ?1,id,?3,?4,?5,?6,?7,?8,?9 FROM ancestors WHERE id<>?10
              ON CONFLICT(trace_id,span_id) DO UPDATE SET {increments}"),
            previous:format!("SELECT parent_id,{own_columns},{columns} FROM ef_telemetry_span_rollups WHERE trace_id=?1 AND span_id=?2"),
            upsert:format!("INSERT INTO ef_telemetry_span_rollups(trace_id,span_id,parent_id,{own_columns},{columns}) VALUES({}) ON CONFLICT(trace_id,span_id) DO UPDATE SET parent_id=excluded.parent_id,{updates}",vec!["?";17].join(",")),
        }
    })
}
fn add_trace(c: &Connection, trace: &str, delta: Counters) -> rusqlite::Result<()> {
    if delta == [0; 7] {
        return Ok(());
    }
    let mut values = vec![Value::Text(trace.into())];
    values.extend(delta.into_iter().map(Value::Integer));
    c.prepare_cached(&statements().trace)?
        .execute(params_from_iter(values))?;
    Ok(())
}
fn propagate(
    c: &Connection,
    trace: &str,
    child: &str,
    parent: Option<&str>,
    delta: Counters,
) -> rusqlite::Result<()> {
    let Some(parent) = parent else {
        return Ok(());
    };
    if delta == [0; 7] || parent == child {
        return Ok(());
    }
    let mut values = params(trace, parent, delta);
    values.push(Value::Text(child.into()));
    // UNION prevents cycles; the changed node is already updated separately.
    c.prepare_cached(&statements().ancestors)?
        .execute(params_from_iter(values))?;
    Ok(())
}
pub(super) fn write(c: &Connection, span: &TelemetrySpan) -> rusqlite::Result<()> {
    let previous = c
        .prepare_cached(&statements().previous)?
        .query_row(rusqlite::params![span.trace_id, span.span_id], |r| {
            Ok((r.get::<_, Option<String>>(0)?, read(r, 1)?, read(r, 8)?))
        })
        .optional()?;
    let exists = previous.is_some();
    let (old_parent, old_own, before) = previous.unwrap_or((None, [0; 7], [0; 7]));
    let next = own(&span.name, span.status_code, &span.attributes);
    let delta = std::array::from_fn(|i| next[i] - old_own[i]);
    if exists && delta == [0; 7] && old_parent == span.parent_span_id {
        return Ok(());
    }
    let after = std::array::from_fn(|i| before[i] + delta[i]);
    let mut values = vec![
        Value::Text(span.trace_id.clone()),
        Value::Text(span.span_id.clone()),
        span.parent_span_id
            .clone()
            .map(Value::Text)
            .unwrap_or(Value::Null),
    ];
    values.extend(next.into_iter().chain(after).map(Value::Integer));
    c.prepare_cached(&statements().upsert)?
        .execute(params_from_iter(values))?;
    if old_parent == span.parent_span_id {
        propagate(
            c,
            &span.trace_id,
            &span.span_id,
            span.parent_span_id.as_deref(),
            delta,
        )?;
    } else {
        propagate(
            c,
            &span.trace_id,
            &span.span_id,
            old_parent.as_deref(),
            before.map(|v| -v),
        )?;
        propagate(
            c,
            &span.trace_id,
            &span.span_id,
            span.parent_span_id.as_deref(),
            after,
        )?;
    }
    add_trace(c, &span.trace_id, delta)
}
