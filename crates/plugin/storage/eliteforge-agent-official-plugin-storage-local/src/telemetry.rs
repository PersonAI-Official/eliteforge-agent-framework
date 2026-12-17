//! Dedicated telemetry storage plugin using the shared SQLite runtime. The
//! schema has no physical foreign keys, triggers or SQLite JSON functions:
//! attribute index rows are maintained in Rust inside the transaction that
//! writes their record, and every query filters, sorts or joins on scalar
//! columns only.
mod aggregate;
mod query;
#[path = "telemetry_rollups.rs"]
mod rollups;
use crate::SqliteDatabase;
use async_trait::async_trait;
use eliteforge_agent_core::*;
use rusqlite::{Connection, Transaction, params, params_from_iter};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const CLEANUP_SLICE_BUDGET: Duration = Duration::from_millis(1500);
const DISK_STAT_TTL_MS: i64 = 250;
const SHED_WARN_INTERVAL_MS: i64 = 60_000;
const TRACE_DELETE_BATCH: usize = 200;
const METRIC_DELETE_BATCH: usize = 1000;
const VACUUM_PAGE_BATCH: usize = 2048;
const TARGET_RATIO_PERCENT: u64 = 85;
const TELEMETRY_SCHEMA_SCOPE: &str = "telemetry";
const TELEMETRY_SCHEMA_VERSION: i64 = 2;

/// `data_json` keeps the complete span or point record (events, links,
/// attributes, data) so reads return exactly what was written; the scalar
/// columns and attribute tables are maintained projections for queries.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS ef_telemetry_traces (
    trace_id TEXT PRIMARY KEY,
    started_at INTEGER NOT NULL,
    ended_at INTEGER,
    status_code INTEGER NOT NULL,
    attributes_json TEXT NOT NULL,
    abandoned INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS ef_telemetry_traces_time ON ef_telemetry_traces(started_at DESC,trace_id DESC);
CREATE INDEX IF NOT EXISTS ef_telemetry_traces_retention ON ef_telemetry_traces(COALESCE(ended_at,started_at) DESC,trace_id DESC) WHERE ended_at IS NOT NULL;
CREATE TABLE IF NOT EXISTS ef_telemetry_trace_attrs (
    trace_id TEXT NOT NULL,
    attribute TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY(attribute,value,trace_id));
CREATE INDEX IF NOT EXISTS ef_telemetry_trace_attribute_trace ON ef_telemetry_trace_attrs(trace_id);
CREATE TABLE IF NOT EXISTS ef_telemetry_spans (
    trace_id TEXT NOT NULL,
    span_id TEXT NOT NULL,
    parent_span_id TEXT,
    name TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    ended_at INTEGER NOT NULL,
    status_code INTEGER NOT NULL,
    data_json TEXT NOT NULL,
    PRIMARY KEY(trace_id,span_id));
CREATE INDEX IF NOT EXISTS ef_telemetry_spans_order ON ef_telemetry_spans(trace_id,started_at,span_id);
CREATE INDEX IF NOT EXISTS ef_telemetry_spans_parent ON ef_telemetry_spans(trace_id,parent_span_id,span_id);
CREATE INDEX IF NOT EXISTS ef_telemetry_spans_name ON ef_telemetry_spans(name,started_at);
CREATE TABLE IF NOT EXISTS ef_telemetry_span_attrs (
    trace_id TEXT NOT NULL,
    span_id TEXT NOT NULL,
    name TEXT NOT NULL,
    attribute TEXT NOT NULL,
    value_num REAL,
    value_text TEXT,
    PRIMARY KEY(trace_id,span_id,attribute));
CREATE INDEX IF NOT EXISTS ef_telemetry_span_attribute_sum ON ef_telemetry_span_attrs(name,attribute,value_num);
CREATE TABLE IF NOT EXISTS ef_telemetry_span_rollups (
    trace_id TEXT NOT NULL,
    span_id TEXT NOT NULL,
    parent_id TEXT,
    own_span_count INTEGER NOT NULL DEFAULT 0,
    own_error_count INTEGER NOT NULL DEFAULT 0,
    own_model_count INTEGER NOT NULL DEFAULT 0,
    own_tool_count INTEGER NOT NULL DEFAULT 0,
    own_input_tokens INTEGER NOT NULL DEFAULT 0,
    own_cached_input_tokens INTEGER NOT NULL DEFAULT 0,
    own_output_tokens INTEGER NOT NULL DEFAULT 0,
    span_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    model_count INTEGER NOT NULL DEFAULT 0,
    tool_count INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    cached_input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(trace_id,span_id));
CREATE TABLE IF NOT EXISTS ef_telemetry_trace_rollups (
    trace_id TEXT PRIMARY KEY,
    span_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    model_count INTEGER NOT NULL DEFAULT 0,
    tool_count INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    cached_input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS ef_telemetry_metric_points (
    point_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    data_json TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS ef_telemetry_metric_time ON ef_telemetry_metric_points(timestamp DESC,point_id DESC);
CREATE INDEX IF NOT EXISTS ef_telemetry_metric_name ON ef_telemetry_metric_points(name,timestamp DESC,point_id DESC);
CREATE TABLE IF NOT EXISTS ef_telemetry_metric_attrs (
    point_id TEXT NOT NULL,
    attribute TEXT NOT NULL,
    value TEXT NOT NULL,
    name TEXT NOT NULL,
    timestamp INTEGER NOT NULL,
    PRIMARY KEY(attribute,value,point_id));
CREATE INDEX IF NOT EXISTS ef_telemetry_metric_attribute_page ON ef_telemetry_metric_attrs(attribute,value,name,timestamp DESC,point_id DESC);
CREATE INDEX IF NOT EXISTS ef_telemetry_metric_attribute_time ON ef_telemetry_metric_attrs(attribute,value,timestamp DESC,point_id DESC);
CREATE INDEX IF NOT EXISTS ef_telemetry_metric_attribute_point ON ef_telemetry_metric_attrs(point_id);";

const DROP_ALL: &str = "DROP TABLE IF EXISTS ef_telemetry_metric_attrs;
DROP TABLE IF EXISTS ef_telemetry_metric_points;
DROP TABLE IF EXISTS ef_telemetry_span_attrs;
DROP TABLE IF EXISTS ef_telemetry_span_rollups;
DROP TABLE IF EXISTS ef_telemetry_trace_rollups;
DROP TABLE IF EXISTS ef_telemetry_spans;
DROP TABLE IF EXISTS ef_telemetry_trace_attrs;
DROP TABLE IF EXISTS ef_telemetry_traces;";
/// Every table a trace owns; cascades are explicit deletes in this order.
const TRACE_TABLES: &[&str] = &[
    "ef_telemetry_trace_attrs",
    "ef_telemetry_spans",
    "ef_telemetry_span_attrs",
    "ef_telemetry_span_rollups",
    "ef_telemetry_trace_rollups",
];

#[derive(Clone)]
pub struct SqliteTelemetryStore {
    pub(super) database: SqliteDatabase,
    pub(super) retention: Arc<std::sync::RwLock<TelemetryRetention>>,
    db_path: PathBuf,
    disk_bytes: Arc<AtomicU64>,
    last_disk_check_ms: Arc<AtomicI64>,
    last_shed_warn_ms: Arc<AtomicI64>,
    dropped_batches: Arc<AtomicU64>,
    cleanup_notify: Arc<tokio::sync::Notify>,
}
fn error(e: impl std::fmt::Display) -> TelemetryError {
    TelemetryError::Storage(e.to_string())
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn json<T: serde::Serialize>(value: &T) -> rusqlite::Result<String> {
    serde_json::to_string(value).map_err(|_| rusqlite::Error::InvalidQuery)
}
fn decode<T: serde::de::DeserializeOwned>(raw: String) -> rusqlite::Result<T> {
    serde_json::from_str(&raw).map_err(|_| rusqlite::Error::InvalidQuery)
}

/// Read the complete span record; `data_json` is the serialized span.
pub(super) struct SpanRow(pub TelemetrySpan);
impl crate::runs::FromRow for SpanRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let mut span: TelemetrySpan = decode(row.get(7)?)?;
        // Scalar columns are authoritative for identity fields.
        span.trace_id = row.get(0)?;
        span.span_id = row.get(1)?;
        span.parent_span_id = row.get(2)?;
        span.name = row.get(3)?;
        span.started_at = row.get(4)?;
        span.ended_at = row.get(5)?;
        span.status_code = row.get(6)?;
        Ok(Self(span))
    }
}
pub(super) const SPAN_COLUMNS: &str =
    "trace_id,span_id,parent_span_id,name,started_at,ended_at,status_code,data_json";

fn ids(
    tx: &Transaction<'_>,
    sql: &str,
    values: impl rusqlite::Params,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = tx.prepare(sql)?;
    let rows = statement.query_map(values, |r| r.get::<_, String>(0))?;
    rows.collect()
}
/// Explicit cascade: attribute rows, spans, span attributes and both rollup
/// tables go before their trace.
pub(super) fn delete_traces(tx: &Transaction<'_>, trace_ids: &[String]) -> rusqlite::Result<()> {
    if trace_ids.is_empty() {
        return Ok(());
    }
    let placeholders = crate::schema::placeholders(trace_ids.len());
    for table in TRACE_TABLES {
        tx.execute(
            &format!("DELETE FROM {table} WHERE trace_id IN ({placeholders})"),
            params_from_iter(trace_ids.iter().cloned()),
        )?;
    }
    tx.execute(
        &format!("DELETE FROM ef_telemetry_traces WHERE trace_id IN ({placeholders})"),
        params_from_iter(trace_ids.iter().cloned()),
    )?;
    Ok(())
}
pub(super) fn delete_points(tx: &Transaction<'_>, point_ids: &[String]) -> rusqlite::Result<()> {
    if point_ids.is_empty() {
        return Ok(());
    }
    let placeholders = crate::schema::placeholders(point_ids.len());
    tx.execute(
        &format!("DELETE FROM ef_telemetry_metric_attrs WHERE point_id IN ({placeholders})"),
        params_from_iter(point_ids.iter().cloned()),
    )?;
    tx.execute(
        &format!("DELETE FROM ef_telemetry_metric_points WHERE point_id IN ({placeholders})"),
        params_from_iter(point_ids.iter().cloned()),
    )?;
    Ok(())
}

/// Attribute maintenance for one record, in the writer's transaction.
pub(super) mod attributes {
    use super::*;
    /// Replace a trace's attribute index with its current attribute map.
    pub fn trace(
        c: &Connection,
        trace_id: &str,
        attributes: &std::collections::BTreeMap<String, String>,
    ) -> rusqlite::Result<()> {
        c.execute(
            "DELETE FROM ef_telemetry_trace_attrs WHERE trace_id=?1",
            [trace_id],
        )?;
        let mut insert = c.prepare("INSERT INTO ef_telemetry_trace_attrs(trace_id,attribute,value) VALUES (?1,?2,?3) ON CONFLICT(attribute,value,trace_id) DO NOTHING")?;
        for (key, value) in attributes {
            insert.execute(params![trace_id, key, value])?;
        }
        Ok(())
    }
    /// Replace a span's attribute index: the text value and, when the value
    /// is numeric, its number for sums.
    pub fn span(c: &Connection, span: &TelemetrySpan) -> rusqlite::Result<()> {
        c.execute(
            "DELETE FROM ef_telemetry_span_attrs WHERE trace_id=?1 AND span_id=?2",
            params![span.trace_id, span.span_id],
        )?;
        let mut insert = c.prepare("INSERT INTO ef_telemetry_span_attrs(trace_id,span_id,name,attribute,value_num,value_text) VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT(trace_id,span_id,attribute) DO NOTHING")?;
        for (key, value) in &span.attributes {
            insert.execute(params![
                span.trace_id,
                span.span_id,
                span.name,
                key,
                value.parse::<f64>().ok(),
                value
            ])?;
        }
        Ok(())
    }
    /// Resource attributes and string point attributes of one metric point.
    pub fn point(c: &Connection, point: &TelemetryMetricPoint) -> rusqlite::Result<()> {
        let mut insert = c.prepare("INSERT INTO ef_telemetry_metric_attrs(point_id,attribute,value,name,timestamp) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(attribute,value,point_id) DO NOTHING")?;
        for (key, value) in &point.resource {
            insert.execute(params![
                point.point_id,
                key,
                value,
                point.name,
                point.timestamp
            ])?;
        }
        if let Some(items) = point
            .data
            .get("attributes")
            .and_then(serde_json::Value::as_array)
        {
            for item in items {
                if let (Some(key), Some(serde_json::Value::String(value))) = (
                    item.get("key").and_then(serde_json::Value::as_str),
                    item.get("value").and_then(|v| v.get("stringValue")),
                ) {
                    insert.execute(params![
                        point.point_id,
                        key,
                        value,
                        point.name,
                        point.timestamp
                    ])?;
                }
            }
        }
        Ok(())
    }
}

/// Merge a trace's attributes with new values (newer values win), update the
/// index and return the stored attribute map.
fn merge_trace(
    tx: &Connection,
    trace: &TelemetryTrace,
) -> rusqlite::Result<std::collections::BTreeMap<String, String>> {
    let current: Option<String> = tx
        .query_row(
            "SELECT attributes_json FROM ef_telemetry_traces WHERE trace_id=?1",
            [&trace.trace_id],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let mut attributes: std::collections::BTreeMap<String, String> =
        current.map(decode).transpose()?.unwrap_or_default();
    attributes.extend(trace.attributes.iter().map(|(k, v)| (k.clone(), v.clone())));
    Ok(attributes)
}

impl SqliteTelemetryStore {
    pub async fn open(
        path: impl Into<PathBuf>,
        retention: TelemetryRetention,
    ) -> Result<Self, TelemetryError> {
        retention.validate()?;
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(error)?;
        }
        let database = SqliteDatabase::open(path).await.map_err(error)?;
        Self::with_database(database, retention).await
    }
    pub async fn with_database(
        database: SqliteDatabase,
        retention: TelemetryRetention,
    ) -> Result<Self, TelemetryError> {
        retention.validate()?;
        database
            .call(|c| -> rusqlite::Result<()> {
                Self::create_schema(c)?;
                Self::abandon_unfinished(c).map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(())
            })
            .await
            .map_err(error)?;
        let db_path = database.path().to_path_buf();
        let initial_journal_limit = journal_size_limit_for(retention.max_bytes);
        database
            .call(move |c| configure_telemetry_wal(c, initial_journal_limit))
            .await
            .map_err(error)?;
        let initial_bytes = measure_disk_bytes(&db_path);
        let store = Self {
            database,
            retention: Arc::new(std::sync::RwLock::new(retention)),
            db_path,
            disk_bytes: Arc::new(AtomicU64::new(initial_bytes)),
            last_disk_check_ms: Arc::new(AtomicI64::new(now())),
            last_shed_warn_ms: Arc::new(AtomicI64::new(0)),
            dropped_batches: Arc::new(AtomicU64::new(0)),
            cleanup_notify: Arc::new(tokio::sync::Notify::new()),
        };
        Ok(store)
    }

    pub fn database(&self) -> &SqliteDatabase {
        &self.database
    }

    /// Host-neutral schema and indexes. Idempotent; safe to replay after a
    /// destructive clear. There are no triggers and no JSON expressions.
    fn create_schema(c: &Connection) -> rusqlite::Result<()> {
        c.execute_batch(SCHEMA)?;
        c.execute_batch(crate::schema::SCHEMA_META)?;
        crate::schema::ensure_version(c, TELEMETRY_SCHEMA_SCOPE, TELEMETRY_SCHEMA_VERSION)
            .map_err(|_| rusqlite::Error::InvalidQuery)
    }

    /// Traces left open by a crashed process never complete: mark them
    /// abandoned at the end of their last known span.
    fn abandon_unfinished(c: &mut Connection) -> Result<(), TelemetryError> {
        let open: Vec<(String, i64)> = {
            let mut statement = c
                .prepare(
                    "SELECT trace_id,started_at FROM ef_telemetry_traces WHERE ended_at IS NULL",
                )
                .map_err(error)?;
            let rows = statement
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(error)?;
            rows.map(|row| row.map_err(error))
                .collect::<Result<_, _>>()?
        };
        if open.is_empty() {
            return Ok(());
        }
        let tx = c.transaction().map_err(error)?;
        {
            let mut update = tx
                .prepare("UPDATE ef_telemetry_traces SET abandoned=1,ended_at=COALESCE((SELECT MAX(ended_at) FROM ef_telemetry_spans s WHERE s.trace_id=ef_telemetry_traces.trace_id),?2) WHERE trace_id=?1")
                .map_err(error)?;
            for (trace_id, started_at) in &open {
                update
                    .execute(params![trace_id, started_at])
                    .map_err(error)?;
            }
        }
        tx.commit().map_err(error)
    }

    fn current_disk_bytes(&self) -> u64 {
        let current_ms = now();
        let last_ms = self.last_disk_check_ms.load(Ordering::Relaxed);
        if current_ms.saturating_sub(last_ms) >= DISK_STAT_TTL_MS {
            return self.refresh_disk_bytes();
        }
        self.disk_bytes.load(Ordering::Relaxed)
    }

    fn refresh_disk_bytes(&self) -> u64 {
        let bytes = measure_disk_bytes(&self.db_path);
        self.disk_bytes.store(bytes, Ordering::Relaxed);
        self.last_disk_check_ms.store(now(), Ordering::Relaxed);
        bytes
    }

    fn should_shed_write(&self, retention: &TelemetryRetention) -> bool {
        let Some(max_bytes) = retention.max_bytes else {
            return false;
        };
        let current = self.current_disk_bytes();
        if current < max_bytes {
            return false;
        }
        self.cleanup_notify.notify_one();
        let dropped = self.dropped_batches.fetch_add(1, Ordering::Relaxed) + 1;
        let current_ms = now();
        let last_warn = self.last_shed_warn_ms.load(Ordering::Relaxed);
        if current_ms.saturating_sub(last_warn) >= SHED_WARN_INTERVAL_MS
            && self
                .last_shed_warn_ms
                .compare_exchange(last_warn, current_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            tracing::warn!(
                event_id = "storage.telemetry_disk_limit_shed",
                disk_bytes = current,
                max_bytes,
                dropped_batches = dropped
            );
        }
        true
    }

    fn notify_if_over_limit(&self, retention: &TelemetryRetention) {
        if let Some(max_bytes) = retention.max_bytes
            && self.current_disk_bytes() >= max_bytes
        {
            self.cleanup_notify.notify_one();
        }
    }

    fn current_retention(&self) -> TelemetryRetention {
        self.retention
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn sqlite_size(c: &Connection) -> rusqlite::Result<(u64, u64, u64, i64)> {
        let page_size: u64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let page_count: u64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let freelist: u64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let auto_vacuum: i64 = c.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
        Ok((page_size, page_count, freelist, auto_vacuum))
    }

    async fn database_bytes(&self) -> u64 {
        self.database
            .call(|c| -> rusqlite::Result<u64> {
                let (ps, pc, _, _) = Self::sqlite_size(c)?;
                Ok(ps.saturating_mul(pc))
            })
            .await
            .unwrap_or(0)
    }

    async fn footprint(&self) -> u64 {
        if is_memory_path(&self.db_path) {
            self.database_bytes().await
        } else {
            self.refresh_disk_bytes()
        }
    }

    async fn reclaim(&self, pages: usize) -> Result<(), TelemetryError> {
        self.database
            .call(move |c| -> rusqlite::Result<()> {
                Self::reclaim_free_pages(c, pages)?;
                let _ = c.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                Ok(())
            })
            .await
            .map_err(error)
    }

    async fn cleanup_bounded(&self, budget: Duration) -> Result<bool, TelemetryError> {
        let policy = self.current_retention();
        let started = Instant::now();
        let mut had_budget_hit = false;

        // Phase 1: expired or over-count records in small independent transactions.
        loop {
            if started.elapsed() >= budget {
                had_budget_hit = true;
                break;
            }
            let trace_cutoff = now().saturating_sub(policy.trace_max_age.as_millis() as i64);
            let metric_cutoff = now().saturating_sub(policy.metric_max_age.as_millis() as i64);
            let max_traces = policy.max_completed_traces;
            let removed = self
                .database
                .call(move |c| -> rusqlite::Result<usize> {
                    let tx = c.transaction()?;
                    let expired = ids(
                        &tx,
                        "SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL AND COALESCE(ended_at,started_at)<?1 LIMIT ?2",
                        params![trace_cutoff, TRACE_DELETE_BATCH as i64],
                    )?;
                    let over = if expired.is_empty() {
                        match max_traces {
                            Some(limit) => ids(
                                &tx,
                                "SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL ORDER BY COALESCE(ended_at,started_at) DESC,trace_id DESC LIMIT ?1 OFFSET ?2",
                                params![TRACE_DELETE_BATCH as i64, limit as i64],
                            )?,
                            None => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };
                    let removed = if !expired.is_empty() || !over.is_empty() {
                        let mut batch = expired;
                        batch.extend(over);
                        delete_traces(&tx, &batch)?;
                        batch.len()
                    } else {
                        let points = ids(
                            &tx,
                            "SELECT point_id FROM ef_telemetry_metric_points WHERE timestamp<?1 LIMIT ?2",
                            params![metric_cutoff, METRIC_DELETE_BATCH as i64],
                        )?;
                        delete_points(&tx, &points)?;
                        points.len()
                    };
                    tx.commit()?;
                    Ok(removed)
                })
                .await
                .map_err(error)?;
            if removed == 0 {
                break;
            }
        }

        let Some(max_bytes) = policy.max_bytes else {
            self.reclaim(1024).await?;
            return Ok(had_budget_hit);
        };

        // Phase 2: real disk footprint (.sqlite3 + -wal + -shm) against the limit.
        let effective_bytes = self.footprint().await;
        if effective_bytes <= max_bytes {
            self.reclaim(1024).await?;
            return Ok(had_budget_hit);
        }
        let target_bytes = (max_bytes.saturating_mul(TARGET_RATIO_PERCENT)) / 100;
        let mut steps = 0usize;
        let mut more_work = false;
        loop {
            if started.elapsed() >= budget {
                more_work = true;
                break;
            }
            steps += 1;
            let checkpoint_now = steps.is_multiple_of(4);
            let step = self
                .database
                .call(move |c| -> rusqlite::Result<CleanupStep> {
                    let (_, _, freelist, auto_vacuum) = Self::sqlite_size(c)?;
                    if freelist > 0 && auto_vacuum == 2 {
                        Self::reclaim_free_pages(c, freelist.min(VACUUM_PAGE_BATCH as u64) as usize)?;
                        if checkpoint_now {
                            let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                        }
                        return Ok(CleanupStep::Reclaimed);
                    }
                    let tx = c.transaction()?;
                    let oldest_trace: Option<i64> = tx
                        .query_row(
                            "SELECT COALESCE(ended_at,started_at) FROM ef_telemetry_traces WHERE ended_at IS NOT NULL ORDER BY COALESCE(ended_at,started_at) ASC,trace_id ASC LIMIT 1",
                            [],
                            |r| r.get(0),
                        )
                        .ok();
                    let oldest_metric: Option<i64> = tx
                        .query_row(
                            "SELECT timestamp FROM ef_telemetry_metric_points ORDER BY timestamp ASC,point_id ASC LIMIT 1",
                            [],
                            |r| r.get(0),
                        )
                        .ok();
                    let deleted = match (oldest_trace, oldest_metric) {
                        (Some(t), Some(m)) if t <= m => Self::oldest_traces(&tx)?,
                        (_, Some(_)) => Self::oldest_points(&tx)?,
                        (Some(_), None) => Self::oldest_traces(&tx)?,
                        (None, None) => 0,
                    };
                    tx.commit()?;
                    if deleted == 0 {
                        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                        return Ok(CleanupStep::Empty);
                    }
                    if checkpoint_now {
                        let _ = c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                    }
                    Ok(CleanupStep::Deleted)
                })
                .await
                .map_err(error)?;
            if matches!(step, CleanupStep::Empty) {
                break;
            }
            if (checkpoint_now || matches!(step, CleanupStep::Deleted))
                && self.footprint().await <= target_bytes
            {
                break;
            }
        }

        let _ = self
            .database
            .call(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);"))
            .await;
        let final_bytes = self.footprint().await;
        Ok(more_work && final_bytes >= max_bytes)
    }
    fn oldest_traces(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
        let batch = ids(
            tx,
            "SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL ORDER BY COALESCE(ended_at,started_at) ASC,trace_id ASC LIMIT ?1",
            params![TRACE_DELETE_BATCH as i64],
        )?;
        delete_traces(tx, &batch)?;
        Ok(batch.len())
    }
    fn oldest_points(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
        let batch = ids(
            tx,
            "SELECT point_id FROM ef_telemetry_metric_points ORDER BY timestamp ASC,point_id ASC LIMIT ?1",
            params![METRIC_DELETE_BATCH as i64],
        )?;
        delete_points(tx, &batch)?;
        Ok(batch.len())
    }

    fn reclaim_free_pages(c: &Connection, limit: usize) -> rusqlite::Result<()> {
        // This pragma yields a row for each reclaimed page. execute_batch stops
        // on the first SQLITE_ROW; drain the statement to perform all its work.
        let mut statement = c.prepare(&format!("PRAGMA incremental_vacuum({limit})"))?;
        let mut rows = statement.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    }
}
#[async_trait]
impl TelemetryStore for SqliteTelemetryStore {
    async fn clear(&self) -> Result<(), TelemetryError> {
        self.database
            .call(|c| -> rusqlite::Result<()> {
                // Dropping tables frees their pages to the freelist in one bulk
                // schema operation, then the schema replay rebuilds them empty.
                c.execute_batch(DROP_ALL)?;
                Self::create_schema(c)?;
                Self::reclaim_free_pages(c, 1024)?;
                // Readers can keep the WAL pinned. A busy checkpoint leaves it for
                // normal checkpointing and does not invalidate the committed reset.
                c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            })
            .await
            .map_err(error)?;
        self.refresh_disk_bytes();
        self.cleanup_notify.notify_one();
        Ok(())
    }

    async fn register_trace(&self, t: TelemetryTrace) -> Result<(), TelemetryError> {
        self.database
            .call(move |c| -> rusqlite::Result<()> {
                let tx = c.transaction()?;
                // Attributes merge with earlier registrations; newer values win.
                let attributes = merge_trace(&tx, &t)?;
                tx.execute(
                    "INSERT INTO ef_telemetry_traces(trace_id,started_at,ended_at,status_code,attributes_json,abandoned) VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(trace_id) DO UPDATE SET started_at=MIN(ef_telemetry_traces.started_at,excluded.started_at),ended_at=excluded.ended_at,status_code=excluded.status_code,attributes_json=excluded.attributes_json,abandoned=excluded.abandoned",
                    params![t.trace_id, t.started_at, t.ended_at, t.status_code, json(&attributes)?, i32::from(t.abandoned)],
                )
                ?;
                attributes::trace(&tx, &t.trace_id, &attributes)?;
                tx.commit()
            })
            .await
            .map_err(error)
    }

    async fn write_spans(&self, spans: Vec<TelemetrySpan>) -> Result<(), TelemetryError> {
        let policy = self.current_retention();
        if self.should_shed_write(&policy) {
            return Ok(());
        }
        self.database
            .call(move |c| -> rusqlite::Result<()> {
                let tx = c.transaction()?;
                for s in spans {
                    // Root spans complete the trace and merge its attributes;
                    // later child spans leave trace metadata untouched.
                    if s.parent_span_id.is_none() {
                        let mut trace = TelemetryTrace {
                            trace_id: s.trace_id.clone(),
                            started_at: s.started_at,
                            ended_at: Some(s.ended_at),
                            status_code: s.status_code,
                            attributes: s.attributes.clone(),
                            abandoned: false,
                        };
                        let previous: Option<(i64, Option<i64>, i32)> = tx
                            .query_row(
                                "SELECT started_at,ended_at,status_code FROM ef_telemetry_traces WHERE trace_id=?1",
                                [&s.trace_id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .ok();
                        if let Some((started_at, ended_at, status_code)) = previous {
                            trace.started_at = started_at.min(s.started_at);
                            trace.ended_at = Some(match ended_at {
                                Some(previous) => previous.max(s.ended_at),
                                None => s.ended_at,
                            });
                            trace.status_code = status_code.max(s.status_code);
                        }
                        let merged = merge_trace(&tx, &trace)?;
                        tx.execute(
                            "INSERT INTO ef_telemetry_traces(trace_id,started_at,ended_at,status_code,attributes_json,abandoned) VALUES (?1,?2,?3,?4,?5,0)
                             ON CONFLICT(trace_id) DO UPDATE SET started_at=excluded.started_at,ended_at=excluded.ended_at,status_code=excluded.status_code,attributes_json=excluded.attributes_json,abandoned=0",
                            params![trace.trace_id, trace.started_at, trace.ended_at, trace.status_code, json(&merged)?],
                        )
                        ?;
                        attributes::trace(&tx, &trace.trace_id, &merged)?;
                    }
                    rollups::write(&tx, &s)?;
                    tx.execute(
                        "INSERT INTO ef_telemetry_spans(trace_id,span_id,parent_span_id,name,started_at,ended_at,status_code,data_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                         ON CONFLICT(trace_id,span_id) DO UPDATE SET parent_span_id=excluded.parent_span_id,name=excluded.name,started_at=excluded.started_at,ended_at=excluded.ended_at,status_code=excluded.status_code,data_json=excluded.data_json",
                        params![s.trace_id, s.span_id, s.parent_span_id, s.name, s.started_at, s.ended_at, s.status_code, json(&s)?],
                    )
                    ?;
                    attributes::span(&tx, &s)?;
                }
                tx.commit()
            })
            .await
            .map_err(error)?;
        self.notify_if_over_limit(&policy);
        Ok(())
    }

    async fn write_metrics(&self, points: Vec<TelemetryMetricPoint>) -> Result<(), TelemetryError> {
        let policy = self.current_retention();
        if self.should_shed_write(&policy) {
            return Ok(());
        }
        self.database
            .call(move |c| -> rusqlite::Result<()> {
                let tx = c.transaction()?;
                for p in points {
                    // Metric retries deduplicate by point identity; the first
                    // write owns the attribute index.
                    let inserted = tx
                        .execute(
                            "INSERT INTO ef_telemetry_metric_points(point_id,name,timestamp,data_json) VALUES (?1,?2,?3,?4) ON CONFLICT(point_id) DO NOTHING",
                            params![p.point_id, p.name, p.timestamp, json(&p)?],
                    )?
                        == 1;
                    if inserted {
                        attributes::point(&tx, &p)?;
                    }
                }
                tx.commit()
            })
            .await
            .map_err(error)?;
        self.notify_if_over_limit(&policy);
        Ok(())
    }

    async fn query_traces(
        &self,
        f: TelemetryTraceFilter,
        offset: usize,
        limit: usize,
    ) -> Result<TelemetryPage<TelemetryTrace>, TelemetryError> {
        query::traces(self, f, offset, limit).await
    }
    async fn query_spans(
        &self,
        ids: Vec<String>,
        offset: usize,
        limit: usize,
    ) -> Result<TelemetryPage<TelemetrySpan>, TelemetryError> {
        query::span_page(self, ids, offset, limit).await
    }
    async fn aggregate_traces(
        &self,
        filter: TelemetryTraceFilter,
        classifications: std::collections::BTreeMap<String, TelemetryTracePredicate>,
        buckets: Option<TelemetryBucketQuery>,
    ) -> Result<TelemetryTraceStatistics, TelemetryError> {
        aggregate::query(self, filter, classifications, buckets).await
    }
    async fn spans(&self, id: String) -> Result<Vec<TelemetrySpan>, TelemetryError> {
        query::spans(self, id).await
    }
    async fn sum_span_attributes(
        &self,
        f: TelemetryTraceFilter,
        name: String,
        attrs: Vec<String>,
    ) -> Result<std::collections::BTreeMap<String, u64>, TelemetryError> {
        query::sums(self, f, name, attrs).await
    }
    async fn metric_points(
        &self,
        filter: TelemetryMetricFilter,
        offset: usize,
        limit: usize,
    ) -> Result<TelemetryPage<TelemetryMetricPoint>, TelemetryError> {
        query::points(self, filter, offset, limit).await
    }
    async fn count_metric_points_by_attribute(
        &self,
        attribute: String,
        value: String,
    ) -> Result<usize, TelemetryError> {
        query::count_points_by_attribute(self, attribute, value).await
    }
    async fn latest_metric(
        &self,
        name: String,
        resource: std::collections::BTreeMap<String, String>,
    ) -> Result<Option<TelemetryMetricPoint>, TelemetryError> {
        query::latest(self, name, resource).await
    }
    async fn query_trace_records(
        &self,
        query: TelemetryRecordQuery,
        root_prefix: Option<&str>,
    ) -> Result<TelemetryPage<TelemetryTraceRecord>, TelemetryError> {
        query::trace_records(self, query, root_prefix).await
    }
    async fn query_root_spans(
        &self,
        selector: TelemetryRootSpanSelector,
        query: TelemetryRecordQuery,
    ) -> Result<TelemetryPage<TelemetrySpanRecord>, TelemetryError> {
        query::root_spans(self, selector, query).await
    }
    async fn distinct_span_attributes(
        &self,
        selector: TelemetryRootSpanSelector,
        attribute: &str,
        query: TelemetryRecordQuery,
    ) -> Result<Vec<String>, TelemetryError> {
        query::distinct_span_attributes(self, selector, attribute, query).await
    }
    async fn ancestor_spans(
        &self,
        trace_id: &str,
        span_id: &str,
    ) -> Result<Vec<TelemetrySpan>, TelemetryError> {
        query::ancestor_spans(self, trace_id, span_id).await
    }
    async fn root_spans(
        &self,
        trace_ids: Vec<String>,
        root_prefix: Option<&str>,
    ) -> Result<std::collections::BTreeMap<String, TelemetrySpan>, TelemetryError> {
        query::root_spans_of(self, trace_ids, root_prefix).await
    }
    async fn trace_root_span(
        &self,
        trace_id: &str,
        root_prefix: Option<&str>,
    ) -> Result<Option<TelemetrySpan>, TelemetryError> {
        query::root_spans_of(self, vec![trace_id.to_owned()], root_prefix)
            .await
            .map(|roots| roots.into_values().next())
    }
    async fn cleanup(&self) -> Result<(), TelemetryError> {
        self.cleanup_bounded(CLEANUP_SLICE_BUDGET).await?;
        Ok(())
    }

    async fn cleanup_step(&self) -> Result<bool, TelemetryError> {
        self.cleanup_bounded(CLEANUP_SLICE_BUDGET).await
    }

    fn cleanup_notifier(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(self.cleanup_notify.clone())
    }

    async fn set_retention(&self, retention: TelemetryRetention) -> Result<(), TelemetryError> {
        retention.validate()?;
        let limit = journal_size_limit_for(retention.max_bytes);
        *self.retention.write().unwrap_or_else(|e| e.into_inner()) = retention;
        self.database
            .call(move |c| configure_telemetry_wal(c, limit))
            .await
            .map_err(error)?;
        self.refresh_disk_bytes();
        self.cleanup_notify.notify_one();
        Ok(())
    }
}
#[derive(Clone)]
pub struct TelemetryStoragePlugin {
    path: PathBuf,
    retention: TelemetryRetention,
}
impl TelemetryStoragePlugin {
    pub fn new(path: impl Into<PathBuf>, retention: TelemetryRetention) -> Self {
        Self {
            path: path.into(),
            retention,
        }
    }
}
#[async_trait]
impl Plugin for TelemetryStoragePlugin {
    fn id(&self) -> &str {
        "storage.telemetry"
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let store = SqliteTelemetryStore::open(self.path.clone(), self.retention.clone())
            .await
            .map_err(|e| PluginError::Message(e.to_string()))?;
        let database = store.database.clone();
        context.provide(database.clone())?;
        context
            .on_shutdown(move || async move { database.close().await.map_err(|e| e.to_string()) });
        context.provide(TelemetryStoreService(Arc::new(store)))
    }
}

enum CleanupStep {
    Reclaimed,
    Deleted,
    Empty,
}

fn is_memory_path(path: &Path) -> bool {
    path.as_os_str() == ":memory:" || path.to_string_lossy().starts_with("file::memory:")
}

fn measure_disk_bytes(path: &Path) -> u64 {
    if is_memory_path(path) {
        return 0;
    }
    ["", "-wal", "-shm"]
        .into_iter()
        .map(|suffix| {
            let mut os = path.as_os_str().to_os_string();
            os.push(suffix);
            std::fs::metadata(PathBuf::from(os))
                .map(|m| m.len())
                .unwrap_or(0)
        })
        .sum()
}

fn journal_size_limit_for(max_bytes: Option<u64>) -> u64 {
    match max_bytes {
        Some(limit) => (limit / 4).clamp(4 * 1024 * 1024, 64 * 1024 * 1024),
        None => 64 * 1024 * 1024,
    }
}

fn configure_telemetry_wal(c: &Connection, journal_size_limit: u64) -> rusqlite::Result<()> {
    c.execute_batch(&format!(
        "PRAGMA wal_autocheckpoint=1000; PRAGMA journal_size_limit={journal_size_limit};"
    ))
}
