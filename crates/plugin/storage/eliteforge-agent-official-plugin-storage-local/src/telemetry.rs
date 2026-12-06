//! Dedicated telemetry storage plugin using the shared SQLite runtime.
mod aggregate;
mod query;
#[path = "telemetry_rollups.rs"]
mod rollups;
use crate::SqliteDatabase;
use async_trait::async_trait;
use eliteforge_agent_core::*;
use rusqlite::{Connection, params};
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
        database.call(|c|->rusqlite::Result<()> {
        let had_span_attributes:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='ef_telemetry_span_attributes')",[],|r|r.get(0))?;
        let had_trace_attributes:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='ef_telemetry_trace_attributes')",[],|r|r.get(0))?;
        let had_attributes:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='ef_telemetry_metric_attributes')",[],|r|r.get(0))?;
        Self::create_schema(c)?;
        if !had_span_attributes {c.execute_batch("INSERT OR IGNORE INTO ef_telemetry_span_attributes SELECT s.trace_id,s.span_id,json_extract(s.data,'$.name'),a.key,CAST(a.value AS REAL) FROM ef_telemetry_spans s,json_each(s.data,'$.attributes') a;")?;}
        if !had_trace_attributes {c.execute_batch("INSERT OR IGNORE INTO ef_telemetry_trace_attributes SELECT t.trace_id,a.key,a.value FROM ef_telemetry_traces t,json_each(t.attributes) a WHERE a.type='text';")?;}
        if !had_attributes {
            c.execute_batch("INSERT OR IGNORE INTO ef_telemetry_metric_attributes SELECT p.point_id,a.key,a.value,p.name,p.timestamp FROM ef_telemetry_metric_points p,json_each(p.data,'$.resource') a WHERE a.type='text';
            INSERT OR IGNORE INTO ef_telemetry_metric_attributes SELECT p.point_id,json_extract(a.value,'$.key'),json_extract(a.value,'$.value.stringValue'),p.name,p.timestamp FROM ef_telemetry_metric_points p,json_each(p.data,'$.data.attributes') a WHERE json_type(a.value,'$.value.stringValue')='text';")?;
        }
        Ok(())}).await.map_err(error)?;
        database.call(rollups::backfill).await.map_err(error)?;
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
                disk_bytes = current,
                max_bytes,
                dropped_batches = dropped,
                "telemetry disk limit reached; shedding new telemetry writes until cleanup catches up"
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
    /// Host-neutral schema, indexes and triggers. Idempotent; safe to replay
    /// after a destructive clear. Host-specific indexes are added by the host.
    pub(super) fn create_schema(c: &Connection) -> rusqlite::Result<()> {
        c.execute_batch("CREATE TABLE IF NOT EXISTS ef_telemetry_traces (trace_id TEXT PRIMARY KEY,started_at INTEGER NOT NULL,ended_at INTEGER,status_code INTEGER NOT NULL,attributes TEXT NOT NULL,abandoned INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS ef_telemetry_trace_attributes(trace_id TEXT NOT NULL REFERENCES ef_telemetry_traces(trace_id) ON DELETE CASCADE,attribute TEXT NOT NULL,value TEXT NOT NULL,PRIMARY KEY(attribute,value,trace_id));
        CREATE INDEX IF NOT EXISTS ef_telemetry_trace_attribute_trace ON ef_telemetry_trace_attributes(trace_id);
        CREATE TRIGGER IF NOT EXISTS ef_telemetry_trace_attribute_insert AFTER INSERT ON ef_telemetry_traces BEGIN INSERT OR IGNORE INTO ef_telemetry_trace_attributes SELECT NEW.trace_id,key,value FROM json_each(NEW.attributes) WHERE type='text'; END;
        CREATE TRIGGER IF NOT EXISTS ef_telemetry_trace_attribute_update AFTER UPDATE OF attributes ON ef_telemetry_traces BEGIN DELETE FROM ef_telemetry_trace_attributes WHERE trace_id=NEW.trace_id; INSERT OR IGNORE INTO ef_telemetry_trace_attributes SELECT NEW.trace_id,key,value FROM json_each(NEW.attributes) WHERE type='text'; END;
        CREATE INDEX IF NOT EXISTS ef_telemetry_traces_time ON ef_telemetry_traces(started_at DESC,trace_id DESC);
        CREATE INDEX IF NOT EXISTS ef_telemetry_traces_retention ON ef_telemetry_traces(COALESCE(ended_at,started_at) DESC,trace_id DESC) WHERE ended_at IS NOT NULL;
        CREATE TABLE IF NOT EXISTS ef_telemetry_spans(trace_id TEXT NOT NULL REFERENCES ef_telemetry_traces(trace_id) ON DELETE CASCADE,span_id TEXT NOT NULL,ended_at INTEGER NOT NULL,data TEXT NOT NULL,PRIMARY KEY(trace_id,span_id));
        CREATE TABLE IF NOT EXISTS ef_telemetry_span_attributes(trace_id TEXT NOT NULL,span_id TEXT NOT NULL,name TEXT NOT NULL,attribute TEXT NOT NULL,value REAL NOT NULL,PRIMARY KEY(trace_id,span_id,attribute),FOREIGN KEY(trace_id,span_id) REFERENCES ef_telemetry_spans(trace_id,span_id) ON DELETE CASCADE);
        CREATE INDEX IF NOT EXISTS ef_telemetry_span_attribute_sum ON ef_telemetry_span_attributes(name,attribute,trace_id,value);
        CREATE TRIGGER IF NOT EXISTS ef_telemetry_span_attribute_insert AFTER INSERT ON ef_telemetry_spans BEGIN INSERT INTO ef_telemetry_span_attributes SELECT NEW.trace_id,NEW.span_id,json_extract(NEW.data,'$.name'),key,CAST(value AS REAL) FROM json_each(NEW.data,'$.attributes'); END;
        CREATE TRIGGER IF NOT EXISTS ef_telemetry_span_attribute_update AFTER UPDATE OF data ON ef_telemetry_spans BEGIN DELETE FROM ef_telemetry_span_attributes WHERE trace_id=NEW.trace_id AND span_id=NEW.span_id; INSERT INTO ef_telemetry_span_attributes SELECT NEW.trace_id,NEW.span_id,json_extract(NEW.data,'$.name'),key,CAST(value AS REAL) FROM json_each(NEW.data,'$.attributes'); END;
        CREATE INDEX IF NOT EXISTS ef_telemetry_spans_parent ON ef_telemetry_spans(trace_id,json_extract(data,'$.parentSpanId'),span_id);
        CREATE TABLE IF NOT EXISTS ef_telemetry_span_rollups(trace_id TEXT NOT NULL REFERENCES ef_telemetry_traces(trace_id) ON DELETE CASCADE,span_id TEXT NOT NULL,parent_id TEXT,own_span_count INTEGER NOT NULL DEFAULT 0,own_error_count INTEGER NOT NULL DEFAULT 0,own_model_count INTEGER NOT NULL DEFAULT 0,own_tool_count INTEGER NOT NULL DEFAULT 0,own_input_tokens INTEGER NOT NULL DEFAULT 0,own_cached_input_tokens INTEGER NOT NULL DEFAULT 0,own_output_tokens INTEGER NOT NULL DEFAULT 0,span_count INTEGER NOT NULL DEFAULT 0,error_count INTEGER NOT NULL DEFAULT 0,model_count INTEGER NOT NULL DEFAULT 0,tool_count INTEGER NOT NULL DEFAULT 0,input_tokens INTEGER NOT NULL DEFAULT 0,cached_input_tokens INTEGER NOT NULL DEFAULT 0,output_tokens INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(trace_id,span_id));
        CREATE TABLE IF NOT EXISTS ef_telemetry_trace_rollups(trace_id TEXT PRIMARY KEY REFERENCES ef_telemetry_traces(trace_id) ON DELETE CASCADE,span_count INTEGER NOT NULL DEFAULT 0,error_count INTEGER NOT NULL DEFAULT 0,model_count INTEGER NOT NULL DEFAULT 0,tool_count INTEGER NOT NULL DEFAULT 0,input_tokens INTEGER NOT NULL DEFAULT 0,cached_input_tokens INTEGER NOT NULL DEFAULT 0,output_tokens INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS ef_telemetry_metric_points(point_id TEXT PRIMARY KEY,name TEXT NOT NULL,timestamp INTEGER NOT NULL,data TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS ef_telemetry_spans_order ON ef_telemetry_spans(trace_id,json_extract(data,'$.startedAt'),span_id);
        CREATE INDEX IF NOT EXISTS ef_telemetry_metric_time ON ef_telemetry_metric_points(timestamp DESC,point_id DESC);
        CREATE INDEX IF NOT EXISTS ef_telemetry_metric_name ON ef_telemetry_metric_points(name,timestamp DESC,point_id DESC);
        CREATE TABLE IF NOT EXISTS ef_telemetry_metric_attributes(point_id TEXT NOT NULL REFERENCES ef_telemetry_metric_points(point_id) ON DELETE CASCADE,attribute TEXT NOT NULL,value TEXT NOT NULL,name TEXT NOT NULL,timestamp INTEGER NOT NULL,PRIMARY KEY(attribute,value,point_id));
        CREATE INDEX IF NOT EXISTS ef_telemetry_metric_attribute_page ON ef_telemetry_metric_attributes(attribute,value,name,timestamp DESC,point_id DESC);
        CREATE INDEX IF NOT EXISTS ef_telemetry_metric_attribute_time ON ef_telemetry_metric_attributes(attribute,value,timestamp DESC,point_id DESC);
        CREATE INDEX IF NOT EXISTS ef_telemetry_metric_attribute_point ON ef_telemetry_metric_attributes(point_id);
        CREATE TRIGGER IF NOT EXISTS ef_telemetry_metric_attribute_insert AFTER INSERT ON ef_telemetry_metric_points BEGIN
          INSERT OR IGNORE INTO ef_telemetry_metric_attributes SELECT NEW.point_id,key,value,NEW.name,NEW.timestamp FROM json_each(NEW.data,'$.resource') WHERE type='text';
          INSERT OR IGNORE INTO ef_telemetry_metric_attributes SELECT NEW.point_id,json_extract(value,'$.key'),json_extract(value,'$.value.stringValue'),NEW.name,NEW.timestamp FROM json_each(NEW.data,'$.data.attributes') WHERE json_type(value,'$.value.stringValue')='text';
        END;
        UPDATE ef_telemetry_traces SET abandoned=1,ended_at=COALESCE((SELECT MAX(ended_at) FROM ef_telemetry_spans s WHERE s.trace_id=ef_telemetry_traces.trace_id),started_at) WHERE ended_at IS NULL;")
    }
    fn sqlite_size(c: &Connection) -> rusqlite::Result<(u64, u64, u64, i64)> {
        let page_size: u64 = c.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let page_count: u64 = c.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        let freelist: u64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
        let auto_vacuum: i64 = c.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
        Ok((page_size, page_count, freelist, auto_vacuum))
    }

    async fn cleanup_bounded(&self, budget: Duration) -> Result<bool, TelemetryError> {
        let policy = self.current_retention();
        let started = Instant::now();
        let mut had_budget_hit = false;

        // Phase 1: delete expired or over-count records in small independent transactions.
        loop {
            if started.elapsed() >= budget {
                had_budget_hit = true;
                break;
            }
            let trace_cutoff = now().saturating_sub(policy.trace_max_age.as_millis() as i64);
            let metric_cutoff = now().saturating_sub(policy.metric_max_age.as_millis() as i64);
            let max_traces = policy.max_completed_traces;
            let deleted = self
                .database
                .call(move |c| -> rusqlite::Result<usize> {
                    let tx = c.transaction()?;
                    let mut removed = tx.execute(
                        "DELETE FROM ef_telemetry_traces WHERE trace_id IN (SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL AND COALESCE(ended_at,started_at)<?1 LIMIT ?2)",
                        params![trace_cutoff, TRACE_DELETE_BATCH as i64],
                    )?;
                    if removed == 0
                        && let Some(limit) = max_traces
                    {
                        removed = tx.execute(
                            "DELETE FROM ef_telemetry_traces WHERE trace_id IN (SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL ORDER BY COALESCE(ended_at,started_at) DESC,trace_id DESC LIMIT ?1 OFFSET ?2)",
                            params![TRACE_DELETE_BATCH as i64, limit as i64],
                        )?;
                    }
                    if removed == 0 {
                        removed = tx.execute(
                            "DELETE FROM ef_telemetry_metric_points WHERE point_id IN (SELECT point_id FROM ef_telemetry_metric_points WHERE timestamp<?1 LIMIT ?2)",
                            params![metric_cutoff, METRIC_DELETE_BATCH as i64],
                        )?;
                    }
                    tx.commit()?;
                    Ok(removed)
                })
                .await
                .map_err(error)?;
            if deleted == 0 {
                break;
            }
        }

        let Some(max_bytes) = policy.max_bytes else {
            self.database
                .call(|c| -> rusqlite::Result<()> {
                    Self::reclaim_free_pages(c, 1024)?;
                    let _ = c.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    Ok(())
                })
                .await
                .map_err(error)?;
            self.refresh_disk_bytes();
            return Ok(had_budget_hit);
        };

        // Phase 2: check real disk footprint (.sqlite3 + -wal + -shm), falling back to page size for in-memory DBs.
        let current_disk = self.refresh_disk_bytes();
        let effective_bytes = if is_memory_path(&self.db_path) {
            self.database
                .call(|c| -> rusqlite::Result<u64> {
                    let (ps, pc, _, _) = Self::sqlite_size(c)?;
                    Ok(ps.saturating_mul(pc))
                })
                .await
                .map_err(error)?
        } else {
            current_disk
        };

        if effective_bytes <= max_bytes {
            self.database
                .call(|c| -> rusqlite::Result<()> {
                    Self::reclaim_free_pages(c, 1024)?;
                    let _ = c.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    Ok(())
                })
                .await
                .map_err(error)?;
            self.refresh_disk_bytes();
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
                        (Some(t), Some(m)) if t <= m => tx.execute(
                            "DELETE FROM ef_telemetry_traces WHERE trace_id IN (SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL ORDER BY COALESCE(ended_at,started_at) ASC,trace_id ASC LIMIT ?1)",
                            params![TRACE_DELETE_BATCH as i64],
                        )?,
                        (_, Some(_)) => tx.execute(
                            "DELETE FROM ef_telemetry_metric_points WHERE point_id IN (SELECT point_id FROM ef_telemetry_metric_points ORDER BY timestamp ASC,point_id ASC LIMIT ?1)",
                            params![METRIC_DELETE_BATCH as i64],
                        )?,
                        (Some(_), None) => tx.execute(
                            "DELETE FROM ef_telemetry_traces WHERE trace_id IN (SELECT trace_id FROM ef_telemetry_traces WHERE ended_at IS NOT NULL ORDER BY COALESCE(ended_at,started_at) ASC,trace_id ASC LIMIT ?1)",
                            params![TRACE_DELETE_BATCH as i64],
                        )?,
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
            if checkpoint_now || matches!(step, CleanupStep::Deleted) {
                let now_bytes = if is_memory_path(&self.db_path) {
                    self.database
                        .call(|c| -> rusqlite::Result<u64> {
                            let (ps, pc, _, _) = Self::sqlite_size(c)?;
                            Ok(ps.saturating_mul(pc))
                        })
                        .await
                        .map_err(error)?
                } else {
                    self.refresh_disk_bytes()
                };
                if now_bytes <= target_bytes {
                    break;
                }
            }
        }

        let _ = self
            .database
            .call(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);"))
            .await;
        let final_bytes = self.refresh_disk_bytes();
        Ok(more_work && final_bytes >= max_bytes)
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
            .call(|c| {
                // Dropping tables frees their pages to the freelist in one bulk
                // schema operation, then the schema replay rebuilds them empty.
                // This is far faster than row-by-row DELETE on large stores.
                c.execute_batch(
                    "DROP TABLE IF EXISTS ef_telemetry_metric_attributes;
                DROP TABLE IF EXISTS ef_telemetry_metric_points;
                DROP TABLE IF EXISTS ef_telemetry_span_attributes;
                DROP TABLE IF EXISTS ef_telemetry_span_rollups;
                DROP TABLE IF EXISTS ef_telemetry_trace_rollups;
                DROP TABLE IF EXISTS ef_telemetry_spans;
                DROP TABLE IF EXISTS ef_telemetry_trace_attributes;
                DROP TABLE IF EXISTS ef_telemetry_traces;",
                )?;
                Self::create_schema(c)?;
                // A bounded pass returns most of the freed pages immediately while
                // staying quick; the periodic reclaimer drains the rest later.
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
                c.execute(
                    "INSERT INTO ef_telemetry_traces VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(trace_id) DO UPDATE SET started_at=MIN(started_at,excluded.started_at),ended_at=excluded.ended_at,status_code=excluded.status_code,attributes=json_patch(attributes,excluded.attributes)",
                    params![
                        t.trace_id,
                        t.started_at,
                        t.ended_at,
                        t.status_code,
                        serde_json::to_string(&t.attributes)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        t.abandoned
                    ],
                )?;
                Ok(())
            })
            .await
            .map_err(error)
    }
    async fn write_spans(&self, spans: Vec<TelemetrySpan>) -> Result<(), TelemetryError> {
        let policy = self.current_retention();
        if self.should_shed_write(&policy) {
            return Ok(());
        }
        self.database.call(move|c|->rusqlite::Result<()> {
            let tx=c.transaction()?;
            for s in spans {
                let root=s.parent_span_id.is_none();
                tx.execute("INSERT INTO ef_telemetry_traces VALUES(?1,?2,?3,?4,?5,0) ON CONFLICT(trace_id) DO UPDATE SET started_at=MIN(started_at,excluded.started_at),ended_at=CASE WHEN ?6 THEN CASE WHEN ended_at IS NULL THEN excluded.ended_at ELSE MAX(ended_at,excluded.ended_at) END ELSE ended_at END,status_code=CASE WHEN ?6 THEN MAX(status_code,excluded.status_code) ELSE status_code END,attributes=CASE WHEN ?6 THEN json_patch(attributes,excluded.attributes) ELSE attributes END,abandoned=CASE WHEN ?6 THEN 0 ELSE abandoned END",params![s.trace_id,s.started_at,root.then_some(s.ended_at),s.status_code,serde_json::to_string(&s.attributes).map_err(|_|rusqlite::Error::InvalidQuery)?,root])?;
                rollups::write(&tx,&s)?;
                let json=serde_json::to_string(&s).map_err(|_|rusqlite::Error::InvalidQuery)?;
                tx.execute("INSERT OR REPLACE INTO ef_telemetry_spans VALUES(?1,?2,?3,?4)",params![s.trace_id,s.span_id,s.ended_at,json])?;
            }
            tx.commit()
        }).await.map_err(error)?;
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
                    let data =
                        serde_json::to_string(&p).map_err(|_| rusqlite::Error::InvalidQuery)?;
                    tx.execute(
                        "INSERT OR IGNORE INTO ef_telemetry_metric_points VALUES(?1,?2,?3,?4)",
                        params![p.point_id, p.name, p.timestamp, data],
                    )?;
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
