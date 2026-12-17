//! Atomic checkpoint persistence. `ef_runs` carries the run identity, status
//! and fencing lease; `ef_run_checkpoints` holds only the active loop cursor
//! and is deleted in the transaction that moves a run to a terminal status.
//! Records arrive as an explicit `RunCommitDelta` in the same transaction.
use crate::SqliteDatabase as Connection;
use crate::{database::begin, lifecycle, runs::*, schema};
mod interactions;
pub(crate) mod records;
mod sessions;

use async_trait::async_trait;
use eliteforge_agent_core::*;
use rusqlite::OptionalExtension;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct SqliteStateStore {
    connection: Connection,
    admission: Arc<Semaphore>,
    max_checkpoint_bytes: usize,
    artifact_files: Option<Arc<crate::FileArtifactStore>>,
}

#[derive(Debug, Clone)]
pub struct SqliteOptions {
    pub busy_timeout: Duration,
    pub max_pending_operations: usize,
    pub max_checkpoint_bytes: usize,
}
impl Default for SqliteOptions {
    fn default() -> Self {
        Self {
            busy_timeout: Duration::from_secs(5),
            max_pending_operations: 64,
            max_checkpoint_bytes: 32 * 1024 * 1024,
        }
    }
}
fn options_valid(options: &SqliteOptions) -> bool {
    !options.busy_timeout.is_zero()
        && options.max_pending_operations != 0
        && options.max_pending_operations <= Semaphore::MAX_PERMITS
        && options.max_checkpoint_bytes != 0
}

impl SqliteStateStore {
    pub async fn open(path: impl AsRef<Path>, options: SqliteOptions) -> Result<Self, StateError> {
        if !options_valid(&options) {
            return Err(StateError::Invalid("SQLite limits must be positive".into()));
        }
        let connection = Connection::open(path).await.map_err(database_error)?;
        Self::with_database(connection, options).await
    }
    pub async fn with_database(
        connection: Connection,
        options: SqliteOptions,
    ) -> Result<Self, StateError> {
        if !options_valid(&options) {
            return Err(StateError::Invalid("SQLite limits must be positive".into()));
        }
        let timeout = options.busy_timeout;
        connection
            .call(move |connection| -> Result<(), StateError> {
                connection.busy_timeout(timeout).map_err(database_error)?;
                schema::initialize(connection)
            })
            .await
            .map_err(schema::worker)?;
        Ok(Self {
            connection,
            admission: Arc::new(Semaphore::new(options.max_pending_operations)),
            max_checkpoint_bytes: options.max_checkpoint_bytes,
            artifact_files: None,
        })
    }

    pub(crate) fn with_artifact_files(mut self, files: Arc<crate::FileArtifactStore>) -> Self {
        self.artifact_files = Some(files);
        self
    }

    pub async fn close(&self) -> Result<(), StateError> {
        self.admission.close();
        Ok(())
    }

    pub(crate) async fn execute_read<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut rusqlite::Connection) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        let permit = self
            .admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StateError::Backend("SQLite store is closed".into()))?;
        self.connection
            .call_read(move |connection| {
                let _permit = permit;
                operation(connection)
            })
            .await
            .map_err(schema::worker)
    }
    pub(crate) async fn execute<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut rusqlite::Connection) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        let permit = self
            .admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StateError::Backend("SQLite store is closed".into()))?;
        self.connection
            .call(move |connection| {
                // The permit belongs to queued SQL, not its cancellable awaiter.
                let _permit = permit;
                operation(connection)
            })
            .await
            .map_err(schema::worker)
    }
}

fn database_error(error: rusqlite::Error) -> StateError {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => {
            StateError::Backend(format!("SQLite error {:?}", failure.code))
        }
        _ => StateError::Backend("SQLite operation failed".into()),
    }
}

fn encode_state(checkpoint: &Checkpoint, max_bytes: usize) -> Result<String, StateError> {
    let encoded = serde_json::to_string(&checkpoint.state)
        .map_err(|_| StateError::Invalid("checkpoint cannot be serialized".into()))?;
    if encoded.len() > max_bytes {
        return Err(StateError::Invalid(
            "checkpoint exceeds storage size limit".into(),
        ));
    }
    Ok(encoded)
}

/// The checkpoint cursor of one active run, reconstructed from its run row.
pub(crate) fn load_checkpoint(
    connection: &rusqlite::Connection,
    run_id: RunId,
    max_bytes: usize,
) -> Result<Checkpoint, StateError> {
    let run = load_run(connection, run_id)?;
    let (revision, loop_id, loop_version, capability_versions, state): (i64, String, i64, Option<String>, String) =
        connection
            .query_row(
                "SELECT revision,loop_id,loop_version,capability_versions_json,state_json FROM ef_run_checkpoints WHERE run_id=?1",
                [run_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()
            .map_err(schema::sql)?
            .ok_or(StateError::NotFound)?;
    if state.len() > max_bytes {
        return Err(StateError::Invalid(
            "stored checkpoint exceeds size limit".into(),
        ));
    }
    let checkpoint = Checkpoint {
        host_metadata: run.host_metadata()?,
        capability_versions: capability_versions
            .map(decode)
            .transpose()?
            .unwrap_or_default(),
        schema_version: 1,
        run_id,
        session_id: run.session_id.clone(),
        execution_scope: run.scope.clone(),
        branch: run.branch.clone(),
        revision: unsigned(revision)?,
        loop_id: loop_id.clone(),
        loop_version: u32::try_from(loop_version)
            .map_err(|_| corrupt("checkpoint loop version"))?,
        status: to_execution(&run.status)?,
        state: decode(state)?,
    };
    checkpoint.validate()?;
    if run.kind.is_empty() {
        return Err(corrupt("stored run kind"));
    }
    Ok(checkpoint)
}

fn capabilities(checkpoint: &Checkpoint) -> Result<Option<String>, StateError> {
    (!checkpoint.capability_versions.is_empty())
        .then(|| encode(&checkpoint.capability_versions))
        .transpose()
}
fn verify_lease(
    connection: &rusqlite::Connection,
    lease: &ExecutionLease,
) -> Result<(), StateError> {
    let run = load_run(connection, lease.run_id)?;
    if run.lease_owner.as_deref() != Some(lease.owner.to_string().as_str())
        || run.lease_generation != lease.generation
        || run.lease_until_ms <= unix_time_ms()
    {
        return Err(StateError::LeaseLost);
    }
    Ok(())
}
fn expiry(now: u64, ttl: Duration) -> Result<u64, StateError> {
    let ttl = u64::try_from(ttl.as_millis())
        .map_err(|_| StateError::Invalid("lease TTL out of range".into()))?;
    if ttl == 0 {
        return Err(StateError::Invalid(
            "lease TTL must be at least one millisecond".into(),
        ));
    }
    now.checked_add(ttl)
        .filter(|v| *v <= i64::MAX as u64)
        .ok_or_else(|| StateError::Invalid("lease expiry out of range".into()))
}

/// Framework commits never take or inspect conversation leases; they only
/// make sure the branch exists and refresh its access time.
pub(crate) fn ensure_branch(
    connection: &rusqlite::Connection,
    session: &str,
    branch: &str,
    now: u64,
) -> Result<(), StateError> {
    connection
        .execute(
            "INSERT INTO ef_branches(session_id,branch,generation,lease_owner,lease_until_ms,accessed_at_ms) VALUES (?1,?2,?3,NULL,0,?4)
             ON CONFLICT(session_id,branch) DO UPDATE SET accessed_at_ms=excluded.accessed_at_ms",
            rusqlite::params![session, branch, RunId::new_v4().to_string(), signed(now)?],
        )
        .map_err(schema::sql)?;
    Ok(())
}

/// History writes change the paging version; message writes also change the
/// context revision of every derived projection.
pub(crate) fn bump_versions(
    connection: &rusqlite::Connection,
    session: &str,
    messages_changed: bool,
) -> Result<(), StateError> {
    connection
        .execute(
            "UPDATE ef_sessions SET history_version=?2,context_revision=context_revision+?3 WHERE id=?1",
            rusqlite::params![session, RunId::new_v4().to_string(), i64::from(messages_changed)],
        )
        .map_err(schema::sql)?;
    Ok(())
}

#[async_trait]
impl StateStore for SqliteStateStore {
    async fn create(
        &self,
        checkpoint: Checkpoint,
        delta: RunCommitDelta,
        previous_run: Option<RunId>,
    ) -> Result<Checkpoint, StateError> {
        checkpoint.validate()?;
        if checkpoint.revision != 0 || checkpoint.status != ExecutionStatus::Running {
            return Err(StateError::Invalid(
                "new checkpoint must start running at revision zero".into(),
            ));
        }
        delta.validate(checkpoint.run_id)?;
        let max_bytes = self.max_checkpoint_bytes;
        let state = encode_state(&checkpoint, max_bytes)?;
        self.execute(move |connection| {
            let tx = begin(connection).map_err(database_error)?;
            let now = unix_time_ms();
            lifecycle::ensure_session(&tx, &checkpoint.session_id)?;
            let id = checkpoint.run_id.to_string();
            // The row this run registered first is not the competing head.
            let scope_active: Option<String> = tx
                .query_row(
                    "SELECT id FROM ef_runs WHERE session_id=?1 AND scope=?2 AND id<>?3 AND status IN ('RUNNING','WAITING')",
                    rusqlite::params![checkpoint.session_id, checkpoint.execution_scope, id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(schema::sql)?;
            match (&scope_active, previous_run) {
                (None, _) => {}
                (Some(active), Some(previous)) if *active == previous.to_string() => {
                    return Err(StateError::Busy);
                }
                (Some(_), _) => return Err(StateError::Conflict),
            }
            // The caller's head must still be the newest run of the scope. A
            // run that started and finished since the caller looked would
            // make this create stale, so it is a conflict rather than a win.
            if let Some(previous) = previous_run {
                // Exclude this run's own row (registered by the lifecycle store
                // just before this create) or it would always be the "latest".
                let latest: Option<String> = tx
                    .query_row(
                        "SELECT id FROM ef_runs WHERE session_id=?1 AND scope=?2 AND id<>?3 AND deleted_at_ms IS NULL ORDER BY ordinal DESC LIMIT 1",
                        rusqlite::params![checkpoint.session_id, checkpoint.execution_scope, id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(schema::sql)?;
                if latest.as_deref() != Some(previous.to_string().as_str()) {
                    return Err(StateError::Conflict);
                }
            }
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_run_checkpoints WHERE run_id=?1)",
                    [&id],
                    |row| row.get(0),
                )
                .map_err(schema::sql)?;
            if exists {
                return Err(StateError::Conflict);
            }
            let host_metadata = encode(&checkpoint.host_metadata)?;
            match load_run(&tx, checkpoint.run_id).optional()? {
                // Registered by the lifecycle store just before this create, or
                // an earlier create attempt that did not reach the checkpoint
                // insert: reconcile, keep kind and lineage. A terminal run
                // identity is never revived.
                Some(row) => {
                    if row.session_id != checkpoint.session_id
                        || row.scope != checkpoint.execution_scope
                        || !is_active(&row.status)
                        || row.deleted_at_ms.is_some()
                    {
                        return Err(StateError::Conflict);
                    }
                    tx.execute(
                        "UPDATE ef_runs SET status='RUNNING',branch=?2,host_metadata_json=?3,started_at_ms=?4 WHERE id=?1",
                        rusqlite::params![id, checkpoint.branch, host_metadata, signed(now)?],
                    )
                    .map_err(schema::sql)?;
                }
                None => {
                    tx.execute(
                        "INSERT INTO ef_runs(id,ordinal,session_id,owner_session_id,root_run_id,parent_run_id,goal_id,scope,branch,kind,status,lease_owner,lease_generation,lease_until_ms,error,result_json,host_metadata_json,started_at_ms,finished_at_ms,deleted_at_ms)
                         VALUES (?1,?9,?2,?2,?1,NULL,NULL,?3,?4,?5,?6,NULL,0,0,NULL,NULL,?7,?8,NULL,NULL)",
                        rusqlite::params![
                            id,
                            checkpoint.session_id,
                            checkpoint.execution_scope,
                            checkpoint.branch,
                            checkpoint.loop_id,
                            from_execution(checkpoint.status),
                            host_metadata,
                            signed(now)?,
                            next_run_ordinal(&tx, &checkpoint.session_id)?
                        ],
                    ).map_err(schema::sql)?;
                }
            }
            let capabilities = capabilities(&checkpoint)?;
            tx.execute(
                "INSERT INTO ef_run_checkpoints(run_id,revision,loop_id,loop_version,capability_versions_json,state_json,updated_at_ms) VALUES (?1,0,?2,?3,?4,?5,?6)",
                rusqlite::params![id, checkpoint.loop_id, checkpoint.loop_version, capabilities, state, signed(now)?],
            ).map_err(schema::sql)?;
            ensure_branch(&tx, &checkpoint.session_id, &checkpoint.branch, now)?;
            let touched = records::apply(
                &tx,
                &checkpoint.session_id,
                checkpoint.run_id,
                &checkpoint.branch,
                &RunRecords {
                    messages: delta.messages,
                    steps: delta.steps,
                    tool_calls: delta.tool_calls,
                    interactions: delta.interactions,
                },
                now,
            )?;
            bump_versions(&tx, &checkpoint.session_id, touched.messages)?;
            tx.commit().map_err(database_error)?;
            Ok(checkpoint)
        })
        .await
    }

    async fn load(&self, run_id: RunId) -> Result<Checkpoint, StateError> {
        let max_bytes = self.max_checkpoint_bytes;
        self.execute_read(move |connection| load_checkpoint(connection, run_id, max_bytes))
            .await
    }

    async fn latest(&self, session_id: &str) -> Result<Option<Checkpoint>, StateError> {
        self.latest_scope(session_id, "main").await
    }

    async fn latest_scope(
        &self,
        session_id: &str,
        scope: &str,
    ) -> Result<Option<Checkpoint>, StateError> {
        let (session_id, scope) = (session_id.to_owned(), scope.to_owned());
        let max_bytes = self.max_checkpoint_bytes;
        self.execute_read(move |connection| {
            let run_id: Option<String> = connection
                .query_row(
                    "SELECT c.run_id FROM ef_run_checkpoints c JOIN ef_runs r ON r.id=c.run_id WHERE r.session_id=?1 AND r.scope=?2 AND r.status IN ('RUNNING','WAITING')",
                    rusqlite::params![session_id, scope],
                    |row| row.get(0),
                )
                .optional()
                .map_err(schema::sql)?;
            run_id
                .map(|id| RunId::parse_str(&id).map_err(|_| corrupt("stored run ID")))
                .transpose()?
                .map(|id| load_checkpoint(connection, id, max_bytes))
                .transpose()
        })
        .await
    }

    async fn claim(
        &self,
        run_id: RunId,
        owner: RunId,
        ttl: Duration,
    ) -> Result<ExecutionLease, StateError> {
        if owner.is_nil() {
            return Err(StateError::Invalid("lease owner cannot be nil".into()));
        }
        self.execute(move |connection| {
            let tx = begin(connection).map_err(database_error)?;
            let run = load_run(&tx, run_id)?;
            if is_terminal(&run.status) {
                return Err(StateError::Conflict);
            }
            let active: bool = tx
                .query_row("SELECT EXISTS(SELECT 1 FROM ef_run_checkpoints WHERE run_id=?1)", [run_id.to_string()], |row| row.get(0))
                .map_err(schema::sql)?;
            if !active {
                return Err(StateError::NotFound);
            }
            let now = unix_time_ms();
            let expires_at_unix_ms = expiry(now, ttl)?;
            if run.lease_owner.is_some() && run.lease_until_ms > now {
                return Err(StateError::Busy);
            }
            let generation = run
                .lease_generation
                .checked_add(1)
                .filter(|g| *g <= i64::MAX as u64)
                .ok_or(StateError::Conflict)?;
            let changed = tx
                .execute(
                    "UPDATE ef_runs SET lease_owner=?2,lease_generation=?3,lease_until_ms=?4 WHERE id=?1 AND lease_generation=?5",
                    rusqlite::params![
                        run_id.to_string(),
                        owner.to_string(),
                        generation,
                        signed(expires_at_unix_ms)?,
                        run.lease_generation as i64
                    ],
                )
                .map_err(database_error)?;
            if changed != 1 {
                return Err(StateError::Conflict);
            }
            tx.commit().map_err(database_error)?;
            Ok(ExecutionLease {
                run_id,
                owner,
                generation,
                expires_at_unix_ms,
            })
        })
        .await
    }

    async fn renew(
        &self,
        lease: &ExecutionLease,
        ttl: Duration,
    ) -> Result<ExecutionLease, StateError> {
        let lease = lease.clone();
        self.execute(move |connection| {
            let tx = begin(connection).map_err(database_error)?;
            verify_lease(&tx, &lease)?;
            let expires_at_unix_ms = expiry(unix_time_ms(), ttl)?;
            let changed = tx
                .execute(
                    "UPDATE ef_runs SET lease_until_ms=?2 WHERE id=?1 AND lease_owner=?3 AND lease_generation=?4",
                    rusqlite::params![
                        lease.run_id.to_string(),
                        signed(expires_at_unix_ms)?,
                        lease.owner.to_string(),
                        lease.generation as i64
                    ],
                )
                .map_err(database_error)?;
            if changed != 1 {
                return Err(StateError::LeaseLost);
            }
            tx.commit().map_err(database_error)?;
            Ok(ExecutionLease {
                expires_at_unix_ms,
                ..lease
            })
        })
        .await
    }

    async fn commit(
        &self,
        lease: &ExecutionLease,
        expected_revision: u64,
        mut next: Checkpoint,
        delta: RunCommitDelta,
    ) -> Result<Checkpoint, StateError> {
        next.validate()?;
        delta.validate(next.run_id)?;
        let lease = lease.clone();
        let max_bytes = self.max_checkpoint_bytes;
        self.execute(move |connection| {
            let tx = begin(connection).map_err(database_error)?;
            verify_lease(&tx, &lease)?;
            let previous = load_checkpoint(&tx, lease.run_id, max_bytes)?;
            if previous.revision != expected_revision || next.revision != expected_revision {
                return Err(StateError::Conflict);
            }
            previous.validate_successor(&next)?;
            next.revision = expected_revision
                .checked_add(1)
                .filter(|v| *v <= i64::MAX as u64)
                .ok_or(StateError::Conflict)?;
            let state = encode_state(&next, max_bytes)?;
            let capabilities = capabilities(&next)?;
            let now = unix_time_ms();
            let changed = tx
                .execute(
                    "UPDATE ef_run_checkpoints SET revision=?2,loop_version=?3,capability_versions_json=?4,state_json=?5,updated_at_ms=?6 WHERE run_id=?1",
                    rusqlite::params![
                        lease.run_id.to_string(),
                        next.revision as i64,
                        next.loop_version,
                        capabilities,
                        state,
                        signed(now)?
                    ],
                )
                .map_err(database_error)?;
            if changed != 1 {
                return Err(StateError::Conflict);
            }
            tx.execute(
                "UPDATE ef_runs SET status=?2,finished_at_ms=CASE WHEN ?3 THEN ?4 ELSE finished_at_ms END WHERE id=?1",
                rusqlite::params![
                    lease.run_id.to_string(),
                    from_execution(next.status),
                    next.status.is_terminal(),
                    signed(now)?
                ],
            )
            .map_err(database_error)?;
            ensure_branch(&tx, &next.session_id, &next.branch, now)?;
            // Cursor-only commits (budget renewals, pure state transitions) must
            // not reload and revalidate every record of the run.
            let empty_delta = delta.is_empty();
            let touched = if empty_delta {
                records::Touched::default()
            } else {
                records::apply(
                    &tx,
                    &next.session_id,
                    next.run_id,
                    &next.branch,
                    &RunRecords {
                        messages: delta.messages,
                        steps: delta.steps,
                        tool_calls: delta.tool_calls,
                        interactions: delta.interactions,
                    },
                    now,
                )?
            };
            // The terminal checkpoint, its lease and pending interactions close together.
            if next.status.is_terminal() {
                tx.execute("DELETE FROM ef_run_checkpoints WHERE run_id=?1", [lease.run_id.to_string()])
                    .map_err(database_error)?;
                tx.execute(
                    "UPDATE ef_runs SET lease_owner=NULL,lease_until_ms=0 WHERE id=?1",
                    [lease.run_id.to_string()],
                )
                .map_err(database_error)?;
                interactions::close_run(&tx, &next.session_id, next.run_id)?;
            }
            // Pure cursor commits (no record change, not terminal) keep the
            // paging version stable for in-flight readers.
            if !empty_delta || next.status.is_terminal() {
                bump_versions(&tx, &next.session_id, touched.messages)?;
            }
            tx.commit().map_err(database_error)?;
            Ok(next)
        })
        .await
    }

    async fn release(&self, lease: &ExecutionLease) -> Result<(), StateError> {
        let lease = lease.clone();
        self.execute(move |connection| {
            let Some(run) = load_run(connection, lease.run_id).optional()? else {
                return Ok(());
            };
            // A terminal commit already released the checkpoint lease.
            if is_terminal(&run.status) {
                return Ok(());
            }
            let changed = connection
                .execute(
                    "UPDATE ef_runs SET lease_owner=NULL,lease_until_ms=0 WHERE id=?1 AND lease_owner=?2 AND lease_generation=?3",
                    rusqlite::params![
                        lease.run_id.to_string(),
                        lease.owner.to_string(),
                        lease.generation as i64
                    ],
                )
                .map_err(database_error)?;
            if changed == 0 {
                return Err(StateError::LeaseLost);
            }
            Ok(())
        })
        .await
    }
}

#[async_trait]
impl crate::extensions::SqliteExtensionHost for SqliteStateStore {
    async fn prepare_extensions(
        &self,
        config: crate::extensions::ExtensionConfig,
    ) -> Result<crate::extensions::ExtensionReport, crate::extensions::ExtensionError> {
        self.execute(move |connection| Ok(config.prepare_connection(connection)))
            .await
            .map_err(|_| crate::extensions::ExtensionError::Worker)?
    }
}
