//! Sessions, goals, managed runs and context keys. State changes are the
//! records themselves: there is no durable session event log. Runs share the
//! unified `ef_runs` row with the execution store and the history reader.
use crate::{SqliteDatabase, database::begin, runs::*, schema, state::records};
use async_trait::async_trait;
use eliteforge_agent_core::*;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const SESSION_COLUMNS: &str = "id,owner_session_id,title,status,revision,history_version,context_revision,metadata_json,created_at_ms,updated_at_ms,deleted_at_ms";

#[derive(Clone)]
pub struct SqliteLifecycleStore {
    database: SqliteDatabase,
    closed: Arc<AtomicBool>,
}

/// A live (non-deleted) session row. Tombstones never reach readers; see
/// `session_tombstoned` for the delete-once fence.
pub(crate) struct SessionRow {
    pub record: SessionRecord,
    #[allow(dead_code)]
    owner_session_id: Option<String>,
    pub history_version: String,
}
impl FromRow for SessionRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let metadata: Value = row
            .get::<_, Option<String>>(7)?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?
            .unwrap_or(Value::Null);
        Ok(Self {
            record: SessionRecord {
                id: row.get(0)?,
                title: row.get(2)?,
                status: decode_enum(row.get(3)?).map_err(|_| rusqlite::Error::InvalidQuery)?,
                revision: row_u64(row.get(4)?)?,
                metadata,
                created_at_ms: row_u64(row.get(8)?)?,
                updated_at_ms: row_u64(row.get(9)?)?,
            },
            owner_session_id: row.get(1)?,
            history_version: row.get(5)?,
        })
    }
}
/// Host metadata is stored on the run row so a terminal run keeps its
/// attribution after the checkpoint is deleted.
fn optional_metadata(metadata: &RunHostMetadata) -> Result<Option<String>, StateError> {
    if metadata.host_context.is_none()
        && metadata.message_provenance.is_none()
        && metadata.assistant_provenance.is_none()
    {
        return Ok(None);
    }
    serde_json::to_string(metadata)
        .map(Some)
        .map_err(|_| StateError::Invalid("run host metadata cannot be encoded".into()))
}

fn row_u64(raw: i64) -> rusqlite::Result<u64> {
    u64::try_from(raw).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(crate) fn session(c: &Connection, id: &str) -> Result<SessionRecord, StateError> {
    session_row(c, id).map(|row| row.record)
}
/// The session with its adapter-managed scalar columns.
pub(crate) fn session_row(c: &Connection, id: &str) -> Result<SessionRow, StateError> {
    c.query_row(
        &format!("SELECT {SESSION_COLUMNS} FROM ef_sessions WHERE id=?1 AND deleted_at_ms IS NULL"),
        [id],
        SessionRow::from_row,
    )
    .optional()
    .map_err(schema::sql)?
    .ok_or(StateError::NotFound)
}
/// True when the identity was deleted: it stays reserved so a late writer
/// cannot resurrect it, matching the lifecycle contract.
pub(crate) fn session_tombstoned(c: &Connection, id: &str) -> Result<bool, StateError> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM ef_sessions WHERE id=?1 AND deleted_at_ms IS NOT NULL)",
        [id],
        |row| row.get(0),
    )
    .map_err(schema::sql)
}
fn deleted_identity() -> StateError {
    StateError::Conflict
}
pub(crate) fn require_session(
    c: &Connection,
    id: &str,
    active: bool,
) -> Result<SessionRecord, StateError> {
    let record = session(c, id)?;
    if active && record.status != SessionStatus::Active {
        return Err(StateError::Conflict);
    }
    Ok(record)
}
/// A blank session is created on first use by execution, conversation, summary
/// and context writers. A deleted identity stays deleted: recreating it is a
/// conflict, never a silent resurrection.
pub(crate) fn ensure_session(c: &Connection, id: &str) -> Result<(), StateError> {
    if id.trim().is_empty() {
        return Err(StateError::Invalid(
            "session identity cannot be blank".into(),
        ));
    }
    match session(c, id) {
        Ok(_) => return require_session(c, id, true).map(|_| ()),
        Err(StateError::NotFound) => {}
        Err(error) => return Err(error),
    }
    if session_tombstoned(c, id)? {
        return Err(deleted_identity());
    }
    let mut record = SessionRecord::new("");
    record.id = id.into();
    insert_session(c, &record)
}
pub(crate) fn insert_session(c: &Connection, record: &SessionRecord) -> Result<(), StateError> {
    if session_tombstoned(c, &record.id)? {
        return Err(deleted_identity());
    }
    let metadata = (!record.metadata.is_null())
        .then(|| encode(&record.metadata))
        .transpose()?;
    c.execute(
        "INSERT INTO ef_sessions(id,owner_session_id,title,status,revision,history_version,context_revision,metadata_json,created_at_ms,updated_at_ms,deleted_at_ms) VALUES (?1,NULL,?2,?3,?4,'0',0,?5,?6,?7,NULL)",
        rusqlite::params![
            record.id,
            record.title,
            encode_enum(&record.status)?,
            signed(record.revision)?,
            metadata,
            signed(record.created_at_ms)?,
            signed(record.updated_at_ms)?
        ],
    )
    .map_err(schema::sql)?;
    Ok(())
}
fn goal(c: &Connection, id: &str) -> Result<GoalRecord, StateError> {
    let record: Option<String> = c
        .query_row("SELECT record FROM ef_goals WHERE id=?1", [id], |r| {
            r.get(0)
        })
        .optional()
        .map_err(schema::sql)?;
    decode(record.ok_or(StateError::NotFound)?)
}
fn write_goal(c: &Connection, record: &GoalRecord) -> Result<(), StateError> {
    c.execute(
        "UPDATE ef_goals SET revision=?2,status=?3,record=?4,updated_at_ms=?5 WHERE id=?1",
        rusqlite::params![
            record.id,
            signed(record.revision)?,
            encode_enum(&record.status)?,
            encode(record)?,
            signed(record.updated_at_ms)?
        ],
    )
    .map_err(schema::sql)?;
    criteria(c, record)
}
fn criteria(c: &Connection, goal: &GoalRecord) -> Result<(), StateError> {
    c.execute("DELETE FROM ef_goal_criteria WHERE goal_id=?1", [&goal.id])
        .map_err(schema::sql)?;
    for (position, criterion) in goal.criteria.iter().enumerate() {
        c.execute(
            "INSERT INTO ef_goal_criteria(goal_id,id,position,record) VALUES (?1,?2,?3,?4)",
            rusqlite::params![goal.id, criterion.id, position as i64, encode(criterion)?],
        )
        .map_err(schema::sql)?;
    }
    Ok(())
}
fn bounded(limit: usize) -> Result<usize, StateError> {
    if limit == 0 || limit > 1000 {
        Err(StateError::Invalid(
            "page size must be between 1 and 1000".into(),
        ))
    } else {
        Ok(limit)
    }
}

/// Expired executions become `RECOVERY_REQUIRED`; their unfinished public
/// records are interrupted and the owning session's active goal pauses.
fn recover_expired(c: &Connection, session_id: Option<&str>) -> Result<usize, StateError> {
    let now = lifecycle_time_ms();
    let expired: Vec<(String, String)> = {
        let mut query = c.prepare(
            "SELECT id,owner_session_id FROM ef_runs WHERE status='RUNNING' AND lease_until_ms<=?1 AND (?2 IS NULL OR session_id=?2 OR owner_session_id=?2)",
        ).map_err(schema::sql)?;
        let rows = query
            .query_map(rusqlite::params![signed(now)?, session_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(schema::sql)?;
        rows.map(|row| row.map_err(schema::sql))
            .collect::<Result<_, _>>()?
    };
    if expired.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = expired.iter().map(|(id, _)| id.clone()).collect();
    c.execute(
        &format!(
            "UPDATE ef_runs SET status='RECOVERY_REQUIRED' WHERE {}",
            in_list("id", ids.len())
        ),
        rusqlite::params_from_iter(ids.iter().cloned()),
    )
    .map_err(schema::sql)?;
    records::interrupt_unfinished(c, &ids, now)?;
    let mut owners: Vec<String> = expired.into_iter().map(|(_, owner)| owner).collect();
    owners.sort();
    owners.dedup();
    for owner in owners {
        let paused: Option<String> = c
            .query_row(
                "SELECT record FROM ef_goals WHERE session_id=?1 AND status='ACTIVE'",
                [&owner],
                |r| r.get(0),
            )
            .optional()
            .map_err(schema::sql)?;
        let Some(mut record) = paused.map(decode::<GoalRecord>).transpose()? else {
            continue;
        };
        record.status = GoalStatus::Paused;
        record.reason = Some("recovery_required".into());
        record.revision = record.revision.checked_add(1).ok_or(StateError::Conflict)?;
        record.updated_at_ms = lifecycle_time_ms();
        write_goal(c, &record)?;
    }
    Ok(ids.len())
}
fn in_list(column: &str, count: usize) -> String {
    format!("{column} IN ({})", schema::placeholders(count))
}

impl SqliteLifecycleStore {
    pub async fn with_database(database: SqliteDatabase) -> Result<Self, StateError> {
        database
            .call(|c| schema::initialize(c))
            .await
            .map_err(schema::worker)?;
        Ok(Self {
            database,
            closed: Arc::default(),
        })
    }
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
    fn open(&self) -> Result<(), tokio_rusqlite::Error<StateError>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(tokio_rusqlite::Error::Error(StateError::Backend(
                "session lifecycle store is closed".into(),
            )));
        }
        Ok(())
    }
    async fn execute<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        self.open().map_err(schema::worker)?;
        self.database.call(operation).await.map_err(schema::worker)
    }
    async fn execute_read<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        self.open().map_err(schema::worker)?;
        self.database
            .call_read(operation)
            .await
            .map_err(schema::worker)
    }
    pub fn database(&self) -> SqliteDatabase {
        self.database.clone()
    }
}

#[async_trait]
impl SessionLifecycleStore for SqliteLifecycleStore {
    async fn create_session(&self, record: SessionRecord) -> Result<SessionRecord, StateError> {
        if record.id.trim().is_empty()
            || record.revision != 0
            || record.status != SessionStatus::Active
        {
            return Err(StateError::Invalid(
                "new sessions must be active at revision zero with a nonempty identity".into(),
            ));
        }
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            insert_session(&tx, &record)?;
            tx.commit().map_err(schema::sql)?;
            Ok(record)
        })
        .await
    }

    async fn get_session(&self, id: &str) -> Result<SessionRecord, StateError> {
        let id = id.to_owned();
        self.execute(move |c| session(c, &id)).await
    }

    async fn list_sessions(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionRecord>, StateError> {
        let limit = bounded(limit)?;
        let after = after.unwrap_or("").to_owned();
        self.execute(move |c| {
            let mut query = c
                .prepare(&format!(
                    "SELECT {SESSION_COLUMNS} FROM ef_sessions WHERE id>?1 AND deleted_at_ms IS NULL ORDER BY id LIMIT ?2"
                ))
                .map_err(schema::sql)?;
            let rows = query
                .query_map(rusqlite::params![after, limit as i64], SessionRow::from_row)
                .map_err(schema::sql)?;
            rows.map(|row| row.map(|row| row.record).map_err(schema::sql))
                .collect()
        })
        .await
    }

    async fn get_sessions(&self, ids: &[String]) -> Result<Vec<Option<SessionRecord>>, StateError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique: Vec<String> = ids
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let found = self
            .execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT {SESSION_COLUMNS} FROM ef_sessions WHERE deleted_at_ms IS NULL AND {}",
                        in_list("id", unique.len())
                    ))
                    .map_err(schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                        Ok((row.get::<_, String>(0)?, SessionRow::from_row(row)?.record))
                    })
                    .map_err(schema::sql)?;
                rows
                    .map(|row| row.map_err(schema::sql))
                    .collect::<Result<std::collections::HashMap<_, _>, _>>()
            })
            .await?;
        Ok(ids.iter().map(|id| found.get(id).cloned()).collect())
    }

    async fn update_session(
        &self,
        mut record: SessionRecord,
        expected: u64,
    ) -> Result<SessionRecord, StateError> {
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            let prior = session(&tx, &record.id)?;
            if prior.revision != expected
                || record.revision != expected
                || prior.created_at_ms != record.created_at_ms
            {
                return Err(StateError::Conflict);
            }
            if record.status == SessionStatus::Archived {
                recover_expired(&tx, Some(&record.id))?;
                if busy(&tx, &record.id, None, lifecycle_time_ms())? {
                    return Err(StateError::Busy);
                }
            }
            record.revision = expected.checked_add(1).ok_or(StateError::Conflict)?;
            record.updated_at_ms = lifecycle_time_ms();
            let metadata = (!record.metadata.is_null()).then(|| encode(&record.metadata)).transpose()?;
            let changed = tx
                .execute(
                    "UPDATE ef_sessions SET title=?2,status=?3,revision=?4,metadata_json=?5,updated_at_ms=?6 WHERE id=?1 AND revision=?7",
                    rusqlite::params![
                        record.id,
                        record.title,
                        encode_enum(&record.status)?,
                        signed(record.revision)?,
                        metadata,
                        signed(record.updated_at_ms)?,
                        signed(expected)?
                    ],
                )
                .map_err(schema::sql)?;
            if changed != 1 {
                return Err(StateError::Conflict);
            }
            tx.commit().map_err(schema::sql)?;
            Ok(record)
        })
        .await
    }

    async fn create_goal(&self, record: GoalRecord) -> Result<GoalRecord, StateError> {
        record.validate()?;
        if record.revision != 0 || record.runs_used != 0 || record.status != GoalStatus::Active {
            return Err(StateError::Invalid(
                "new goal must be active at revision zero with no judged runs".into(),
            ));
        }
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            require_session(&tx, &record.session_id, true)?;
            tx.execute(
                "INSERT INTO ef_goals(id,session_id,revision,status,record,created_at_ms,updated_at_ms) VALUES (?1,?2,0,?3,?4,?5,?6)",
                rusqlite::params![record.id, record.session_id, encode_enum(&record.status)?, encode(&record)?, signed(record.created_at_ms)?, signed(record.updated_at_ms)?],
            )
            .map_err(schema::sql)?;
            criteria(&tx, &record)?;
            tx.commit().map_err(schema::sql)?;
            Ok(record)
        })
        .await
    }

    async fn get_goal(&self, id: &str) -> Result<GoalRecord, StateError> {
        let id = id.to_owned();
        self.execute(move |c| goal(c, &id)).await
    }

    async fn active_goal(&self, id: &str) -> Result<Option<GoalRecord>, StateError> {
        let id = id.to_owned();
        self.execute(move |c| {
            let record: Option<String> = c
                .query_row(
                    "SELECT record FROM ef_goals WHERE session_id=?1 AND status IN ('ACTIVE','PAUSED','BLOCKED')",
                    [&id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(schema::sql)?;
            record.map(decode).transpose()
        })
        .await
    }

    async fn list_goals(&self, session: &str) -> Result<Vec<GoalRecord>, StateError> {
        let id = session.to_owned();
        self.execute(move |c| {
            let mut query = c
                .prepare(
                    "SELECT record FROM ef_goals WHERE session_id=?1 ORDER BY created_at_ms,id",
                )
                .map_err(schema::sql)?;
            let rows = query
                .query_map([id], |r| r.get::<_, String>(0))
                .map_err(schema::sql)?;
            rows.map(|raw| decode(raw.map_err(schema::sql)?)).collect()
        })
        .await
    }

    async fn update_goal(
        &self,
        mut record: GoalRecord,
        expected: u64,
    ) -> Result<GoalRecord, StateError> {
        record.validate()?;
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            let prior = goal(&tx, &record.id)?;
            require_session(&tx, &record.session_id, true)?;
            if prior.revision != expected
                || record.revision != expected
                || prior.session_id != record.session_id
                || (!prior.status.is_open() && record.status != GoalStatus::Cleared)
            {
                return Err(StateError::Conflict);
            }
            // A new judged run records exactly one judgement.
            if record.last_run_id != prior.last_run_id
                && let (Some(run_id), Some(_)) = (record.last_run_id, &record.last_decision)
            {
                let run = load_run(&tx, run_id)?;
                if run.goal_id.as_deref() != Some(record.id.as_str()) {
                    return Err(StateError::Conflict);
                }
                if matches!(
                    run.status.as_str(),
                    FAILED | CANCELLED | EXHAUSTED | RECOVERY_REQUIRED
                ) {
                    return Err(StateError::Invalid(
                        "a failed, cancelled, exhausted or unrecovered run cannot be judged".into(),
                    ));
                }
                tx.execute(
                    "INSERT INTO ef_goal_judgments(goal_id,run_id,judged_at_ms) VALUES (?1,?2,?3)",
                    rusqlite::params![record.id, run_id.to_string(), signed(lifecycle_time_ms())?],
                )
                .map_err(schema::sql)?;
            }
            record.revision = expected.checked_add(1).ok_or(StateError::Conflict)?;
            record.updated_at_ms = lifecycle_time_ms();
            write_goal(&tx, &record)?;
            tx.commit().map_err(schema::sql)?;
            Ok(record)
        })
        .await
    }

    async fn find_active_goal_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<Vec<String>, StateError> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique: Vec<String> = session_ids
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let found = self
            .execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT DISTINCT g.session_id FROM ef_goals g JOIN ef_sessions s ON s.id=g.session_id AND s.deleted_at_ms IS NULL WHERE g.status IN ('ACTIVE','PAUSED','BLOCKED') AND {}",
                        in_list("g.session_id", unique.len())
                    ))
                    .map_err(schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |r| r.get::<_, String>(0))
                    .map_err(schema::sql)?;
                rows.map(|row| row.map_err(schema::sql)).collect::<Result<std::collections::HashSet<_>, _>>()
            })
            .await?;
        let mut result = Vec::new();
        for id in session_ids {
            if found.contains(id) && !result.contains(id) {
                result.push(id.clone());
            }
        }
        Ok(result)
    }

    async fn register_run(&self, run: ManagedRun, resume: bool) -> Result<(), StateError> {
        if run.execution_scope.trim().is_empty() || run.kind.trim().is_empty() {
            return Err(StateError::Invalid(
                "run scope and kind cannot be blank".into(),
            ));
        }
        if run.status != ManagedRunStatus::Running {
            return Err(StateError::Invalid("admitted run must be running".into()));
        }
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            ensure_session(&tx, &run.session_id)?;
            let now = lifecycle_time_ms();
            let occupied: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE session_id=?1 AND scope=?2 AND id<>?3 AND ((status='RUNNING' AND lease_until_ms>?4) OR status='WAITING'))",
                    rusqlite::params![run.session_id, run.execution_scope, run.id.to_string(), signed(now)?],
                    |r| r.get(0),
                )
                .map_err(schema::sql)?;
            if occupied {
                return Err(StateError::Busy);
            }
            let mut owner = run.session_id.clone();
            if let Some(parent) = run.parent_run_id {
                // Child runs belong to their parent's owning (root) session.
                owner = load_run(&tx, parent)?.owner_session_id;
                require_session(&tx, &owner, true)?;
                if owner != run.session_id {
                    tx.execute(
                        "UPDATE ef_sessions SET owner_session_id=?2 WHERE id=?1",
                        rusqlite::params![run.session_id, owner],
                    )
                    .map_err(schema::sql)?;
                }
            }
            let deleted: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE session_id IN (?1,?2) AND root_run_id=?3 AND deleted_at_ms IS NOT NULL)",
                    rusqlite::params![run.session_id, owner, run.root_run_id.to_string()],
                    |r| r.get(0),
                )
                .map_err(schema::sql)?;
            if deleted {
                return Err(StateError::NotFound);
            }
            if let Some(id) = &run.goal_id
                && goal(&tx, id)?.session_id != owner
            {
                return Err(StateError::Conflict);
            }
            let previous = load_run(&tx, run.id).optional()?;
            let admission = signed(run.lease_until_ms)?;
            match (previous, resume) {
                (Some(old), true) => {
                    if old.session_id != run.session_id || old.scope != run.execution_scope {
                        return Err(StateError::Busy);
                    }
                    if old.status == RUNNING && old.lease_until_ms > now {
                        return Err(StateError::Busy);
                    }
                    // Resume admission precedes claiming the checkpoint: the
                    // previous attempt's lease never fences the new executor.
                    tx.execute(
                        "UPDATE ef_runs SET status='RUNNING',lease_until_ms=?2,lease_owner=NULL,branch=?3,goal_id=?4,root_run_id=?5,parent_run_id=?6,started_at_ms=MIN(started_at_ms,?7),finished_at_ms=NULL,error=NULL,result_json=NULL,host_metadata_json=COALESCE(?8,host_metadata_json) WHERE id=?1",
                        rusqlite::params![
                            run.id.to_string(),
                            admission,
                            run.conversation_branch,
                            run.goal_id,
                            run.root_run_id.to_string(),
                            run.parent_run_id.map(|id| id.to_string()),
                            signed(run.started_at_ms)?,
                            optional_metadata(&run.host_metadata)?
                        ],
                    )
                    .map_err(schema::sql)?;
                }
                // The execution store registered the row first; keep its
                // managed fields and only apply admission and lineage.
                (Some(old), false) => {
                    if old.session_id != run.session_id || old.scope != run.execution_scope || !is_active(&old.status) {
                        return Err(StateError::Conflict);
                    }
                    tx.execute(
                        "UPDATE ef_runs SET lease_until_ms=CASE WHEN lease_owner IS NULL THEN ?2 ELSE lease_until_ms END,branch=?3,goal_id=?4,root_run_id=?5,parent_run_id=?6,owner_session_id=?7,started_at_ms=MIN(started_at_ms,?8) WHERE id=?1",
                        rusqlite::params![
                            run.id.to_string(),
                            admission,
                            run.conversation_branch,
                            run.goal_id,
                            run.root_run_id.to_string(),
                            run.parent_run_id.map(|id| id.to_string()),
                            owner,
                            signed(run.started_at_ms)?
                        ],
                    )
                    .map_err(schema::sql)?;
                }
                (None, true) => return Err(StateError::NotFound),
                (None, false) => {
                    tx.execute(
                        "INSERT INTO ef_runs(id,ordinal,session_id,owner_session_id,root_run_id,parent_run_id,goal_id,scope,branch,kind,status,lease_owner,lease_generation,lease_until_ms,error,result_json,host_metadata_json,started_at_ms,finished_at_ms,deleted_at_ms) VALUES (?1,?13,?2,?3,?4,?5,?6,?7,?8,?9,'RUNNING',NULL,0,?10,NULL,NULL,?12,?11,NULL,NULL)",
                        rusqlite::params![
                            run.id.to_string(),
                            run.session_id,
                            owner,
                            run.root_run_id.to_string(),
                            run.parent_run_id.map(|id| id.to_string()),
                            run.goal_id,
                            run.execution_scope,
                            run.conversation_branch,
                            run.kind,
                            admission,
                            signed(run.started_at_ms)?,
                            optional_metadata(&run.host_metadata)?,
                            next_run_ordinal(&tx, &run.session_id)?
                        ],
                    )
                    .map_err(schema::sql)?;
                }
            }
            tx.commit().map_err(schema::sql)?;
            Ok(())
        })
        .await
    }

    async fn finish_run(&self, run: ManagedRun) -> Result<(), StateError> {
        let status = run.status.clone();
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            let changed = tx
                .execute(
                    // A live checkpoint lease stays with its executor until release.
                    "UPDATE ef_runs SET status=?2,result_json=?3,error=?4,finished_at_ms=?5,lease_until_ms=CASE WHEN lease_owner IS NULL THEN 0 ELSE lease_until_ms END WHERE id=?1",
                    rusqlite::params![
                        run.id.to_string(),
                        from_managed(status.clone()),
                        run.result.as_ref().map(encode).transpose()?,
                        run.error,
                        optional_signed(run.finished_at_ms)?
                    ],
                )
                .map_err(schema::sql)?;
            if changed != 1 {
                return Err(StateError::Conflict);
            }
            // Waiting for input is a resumable attempt, not a reason to pause
            // the owning goal; every other non-completed outcome pauses it.
            if !matches!(status, ManagedRunStatus::Completed | ManagedRunStatus::AwaitingInput)
                && let Some(id) = &run.goal_id
            {
                let mut record = goal(&tx, id)?;
                if record.status == GoalStatus::Active {
                    record.status = GoalStatus::Paused;
                    record.reason = Some(
                        match status {
                            ManagedRunStatus::Exhausted => "execution_exhausted",
                            ManagedRunStatus::Cancelled => "execution_cancelled",
                            ManagedRunStatus::RecoveryRequired => "recovery_required",
                            _ => "execution_failed",
                        }
                        .into(),
                    );
                    record.revision += 1;
                    record.updated_at_ms = lifecycle_time_ms();
                    write_goal(&tx, &record)?;
                }
            }
            tx.commit().map_err(schema::sql)?;
            Ok(())
        })
        .await
    }

    async fn get_run(&self, id: RunId) -> Result<ManagedRun, StateError> {
        self.execute_read(move |c| load_run(c, id)?.managed()).await
    }

    async fn find_runs(&self, ids: &[RunId]) -> Result<Vec<Option<ManagedRun>>, StateError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique: Vec<String> = ids
            .iter()
            .map(ToString::to_string)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let found: std::collections::HashMap<String, ManagedRun> = self
            .execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT {} FROM ef_runs WHERE {}",
                        RUN_COLUMNS,
                        in_list("id", unique.len())
                    ))
                    .map_err(schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(unique.iter().cloned()), |row| {
                        Ok((row.get::<_, String>(1)?, RunRow::from_row(row)?))
                    })
                    .map_err(schema::sql)?;
                let runs = rows
                    .map(|row| row.map_err(schema::sql))
                    .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
                runs.into_iter()
                    .map(|(id, row)| Ok((id, row.managed()?)))
                    .collect()
            })
            .await?;
        Ok(ids
            .iter()
            .map(|id| found.get(&id.to_string()).cloned())
            .collect())
    }

    async fn list_runs(&self, session: &str) -> Result<Vec<ManagedRun>, StateError> {
        let id = session.to_owned();
        self.execute_read(move |c| {
            let mut query = c
                .prepare(&format!(
                    "SELECT {RUN_COLUMNS} FROM ef_runs WHERE session_id=?1 OR owner_session_id=?1 ORDER BY ordinal"
                ))
                .map_err(schema::sql)?;
            let rows = query.query_map([id], RunRow::from_row).map_err(schema::sql)?;
            rows.map(|row| row.map_err(schema::sql)?.managed()).collect()
        })
        .await
    }

    async fn recover_expired_runs(&self) -> Result<usize, StateError> {
        self.execute(|c| {
            let tx = begin(c).map_err(schema::sql)?;
            let recovered = recover_expired(&tx, None)?;
            tx.commit().map_err(schema::sql)?;
            Ok(recovered)
        })
        .await
    }

    async fn read_context(
        &self,
        session: &str,
        key: &str,
    ) -> Result<Option<(u64, Value)>, StateError> {
        let (session, key) = (session.to_owned(), key.to_owned());
        self.execute(move |c| {
            require_session(c, &session, false)?;
            let row: Option<(i64, String)> = c
                .query_row(
                    "SELECT revision,value_json FROM ef_session_kv WHERE session_id=?1 AND key=?2",
                    rusqlite::params![session, key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(schema::sql)?;
            row.map(|(revision, value)| Ok((unsigned(revision)?, decode(value)?)))
                .transpose()
        })
        .await
    }

    async fn read_contexts(
        &self,
        session_ids: &[String],
        key: &str,
    ) -> Result<Vec<Option<(u64, Value)>>, StateError> {
        if session_ids.is_empty() {
            return Ok(Vec::new());
        }
        let unique: Vec<String> = session_ids
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let key = key.to_owned();
        let found = self
            .execute_read(move |c| {
                let mut query = c
                    .prepare(&format!(
                        "SELECT session_id,revision,value_json FROM ef_session_kv WHERE key=?1 AND {}",
                        in_list("session_id", unique.len())
                    ))
                    .map_err(schema::sql)?;
                let rows = query
                    .query_map(rusqlite::params_from_iter(std::iter::once(key).chain(unique.iter().cloned())), |row| {
                        Ok((row.get::<_, String>(0)?, (unsigned(row.get::<_, i64>(1)?).map_err(|_| rusqlite::Error::InvalidQuery)?, decode::<Value>(row.get::<_, String>(2)?).map_err(|_| rusqlite::Error::InvalidQuery)?)))
                    })
                    .map_err(schema::sql)?;
                rows.map(|row| row.map_err(schema::sql)).collect::<Result<std::collections::HashMap<_, _>, _>>()
            })
            .await?;
        Ok(session_ids
            .iter()
            .map(|id| found.get(id).cloned())
            .collect())
    }

    async fn write_context(
        &self,
        session: &str,
        key: &str,
        expected: Option<u64>,
        value: Value,
    ) -> Result<u64, StateError> {
        if key.trim().is_empty() {
            return Err(StateError::Invalid("context key cannot be blank".into()));
        }
        let (session, key) = (session.to_owned(), key.to_owned());
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            require_session(&tx, &session, true)?;
            let prior: Option<i64> = tx
                .query_row(
                    "SELECT revision FROM ef_session_kv WHERE session_id=?1 AND key=?2",
                    rusqlite::params![session, key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(schema::sql)?;
            if prior.map(|v| v.max(0) as u64) != expected {
                return Err(StateError::Conflict);
            }
            let revision = prior.map_or(Some(0), |v| v.checked_add(1)).ok_or(StateError::Conflict)?;
            tx.execute(
                "INSERT INTO ef_session_kv(session_id,key,revision,value_json,updated_at_ms) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(session_id,key) DO UPDATE SET revision=excluded.revision,value_json=excluded.value_json,updated_at_ms=excluded.updated_at_ms",
                rusqlite::params![session, key, revision, text(&value)?, signed(lifecycle_time_ms())?],
            )
            .map_err(schema::sql)?;
            tx.commit().map_err(schema::sql)?;
            Ok(revision.max(0) as u64)
        })
        .await
    }

    async fn attach_artifact(
        &self,
        session: &str,
        artifact: &str,
        owned: bool,
    ) -> Result<(), StateError> {
        let (session, artifact) = (session.to_owned(), artifact.to_owned());
        if crate::ArtifactId::parse(artifact.clone()).is_err() {
            return Err(StateError::Invalid("artifact ID cannot be blank".into()));
        }
        self.execute(move |c| {
            let tx = begin(c).map_err(schema::sql)?;
            require_session(&tx, &session, true)?;
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_artifacts WHERE id=?1)",
                    [&artifact],
                    |r| r.get(0),
                )
                .map_err(schema::sql)?;
            if !exists {
                return Err(StateError::NotFound);
            }
            tx.execute(
                "INSERT INTO ef_session_artifacts(session_id,artifact_id) VALUES (?1,?2) ON CONFLICT(session_id,artifact_id) DO NOTHING",
                rusqlite::params![session, artifact],
            )
            .map_err(schema::sql)?;
            if owned {
                tx.execute("UPDATE ef_artifacts SET owned=1 WHERE id=?1", [&artifact])
                    .map_err(schema::sql)?;
            }
            tx.execute(
                "UPDATE ef_artifacts SET pending_delete=0 WHERE id=?1",
                [&artifact],
            )
            .map_err(schema::sql)?;
            tx.commit().map_err(schema::sql)?;
            Ok(())
        })
        .await
    }

    async fn has_artifact(&self, session: &str, artifact: &str) -> Result<bool, StateError> {
        let (session, artifact) = (session.to_owned(), artifact.to_owned());
        self.execute_read(move |c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM ef_session_artifacts WHERE session_id=?1 AND artifact_id=?2)",
                rusqlite::params![session, artifact],
                |row| row.get(0),
            )
            .map_err(schema::sql)
        })
        .await
    }
}

fn text(value: &Value) -> Result<String, StateError> {
    encode(value)
}

/// Database visibility is authoritative; failed file cleanup remains retryable.
pub(crate) async fn cleanup_artifacts(database: &SqliteDatabase, files: &crate::FileArtifactStore) {
    use crate::{ArtifactError, ArtifactId, ArtifactStore};
    let result = database
        .transaction(async {
            let ids = database
                .call(|c| -> Result<Vec<String>, StateError> {
                    let mut query = c.prepare("SELECT id FROM ef_artifacts WHERE pending_delete=1").map_err(schema::sql)?;
                    let rows = query.query_map([], |r| r.get::<_, String>(0)).map_err(schema::sql)?;
                    rows.map(|row| row.map_err(schema::sql)).collect::<Result<_, _>>()
                })
                .await
                .map_err(schema::worker)?;
            for id in ids {
                let artifact = ArtifactId::parse(id.clone())
                    .map_err(|e| StateError::Invalid(e.to_string()))?;
                match files.remove(&artifact, tokio_util::sync::CancellationToken::new()).await {
                    Ok(()) | Err(ArtifactError::NotFound) => {
                        database
                            .call(move |c| {
                                c.execute("DELETE FROM ef_artifacts WHERE id=?1 AND pending_delete=1", [&id]).map_err(schema::sql)?;
                                Ok(())
                            })
                            .await
                            .map_err(schema::worker)?;
                    }
                    Err(error) => tracing::warn!(event_id="storage.session_artifact_cleanup_retry", artifact_id=%id, error=%error),
                }
            }
            Ok(())
        })
        .await;
    if let Err(error) = result {
        tracing::warn!(event_id="storage.session_artifact_cleanup_retry", error=%error);
    }
}
