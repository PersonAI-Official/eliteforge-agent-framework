//! The unified `ef_runs` row: managed run, history run and the durable
//! checkpoint lease share one identity and one status vocabulary.
use eliteforge_agent_core::*;
use rusqlite::{Connection, OptionalExtension};
use serde::{Serialize, de::DeserializeOwned};

/// Row mapping without a derive: every column is read by its declared position.
pub(crate) trait FromRow: Sized {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self>;
}
/// `NotFound` is a valid lookup outcome for optional reads.
pub(crate) trait OptionalNotFound {
    type Output;
    fn optional(self) -> Result<Option<Self::Output>, StateError>;
}
impl<T> OptionalNotFound for Result<T, StateError> {
    type Output = T;
    fn optional(self) -> Result<Option<T>, StateError> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(StateError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// Statuses that hold the "one active run per scope" slot.
pub(crate) const RUNNING: &str = "RUNNING";
pub(crate) const WAITING: &str = "WAITING";
pub(crate) const COMPLETED: &str = "COMPLETED";
pub(crate) const CANCELLED: &str = "CANCELLED";
pub(crate) const FAILED: &str = "FAILED";
pub(crate) const EXHAUSTED: &str = "EXHAUSTED";
pub(crate) const RECOVERY_REQUIRED: &str = "RECOVERY_REQUIRED";

pub(crate) fn from_execution(status: ExecutionStatus) -> &'static str {
    match status {
        ExecutionStatus::Running => RUNNING,
        ExecutionStatus::Waiting => WAITING,
        ExecutionStatus::Completed => COMPLETED,
        ExecutionStatus::Cancelled => CANCELLED,
        ExecutionStatus::Failed => FAILED,
    }
}
pub(crate) fn from_managed(status: ManagedRunStatus) -> &'static str {
    match status {
        ManagedRunStatus::Running => RUNNING,
        ManagedRunStatus::AwaitingInput => WAITING,
        ManagedRunStatus::Completed => COMPLETED,
        ManagedRunStatus::Exhausted => EXHAUSTED,
        ManagedRunStatus::Failed => FAILED,
        ManagedRunStatus::Cancelled => CANCELLED,
        ManagedRunStatus::RecoveryRequired => RECOVERY_REQUIRED,
    }
}
/// The checkpoint cursor of a recovered run is still running from the loop's
/// point of view; an exhausted run completed its loop.
pub(crate) fn to_execution(status: &str) -> Result<ExecutionStatus, StateError> {
    Ok(match status {
        RUNNING | RECOVERY_REQUIRED => ExecutionStatus::Running,
        WAITING => ExecutionStatus::Waiting,
        COMPLETED | EXHAUSTED => ExecutionStatus::Completed,
        CANCELLED => ExecutionStatus::Cancelled,
        FAILED => ExecutionStatus::Failed,
        _ => return Err(corrupt("run status")),
    })
}
pub(crate) fn to_managed(status: &str) -> Result<ManagedRunStatus, StateError> {
    Ok(match status {
        RUNNING => ManagedRunStatus::Running,
        WAITING => ManagedRunStatus::AwaitingInput,
        COMPLETED => ManagedRunStatus::Completed,
        EXHAUSTED => ManagedRunStatus::Exhausted,
        FAILED => ManagedRunStatus::Failed,
        CANCELLED => ManagedRunStatus::Cancelled,
        RECOVERY_REQUIRED => ManagedRunStatus::RecoveryRequired,
        _ => return Err(corrupt("run status")),
    })
}
/// Same projection the former managed-run bridge wrote for history readers.
pub(crate) fn to_history(status: &str) -> Result<HistoryStatus, StateError> {
    Ok(match status {
        RUNNING => HistoryStatus::Running,
        WAITING => HistoryStatus::Waiting,
        CANCELLED => HistoryStatus::Interrupted,
        FAILED => HistoryStatus::Failed,
        RECOVERY_REQUIRED => HistoryStatus::Unknown,
        COMPLETED | EXHAUSTED => HistoryStatus::Completed,
        _ => return Err(corrupt("run status")),
    })
}
/// Allocate the next run order key of a session inside the caller's
/// transaction. Order keys come from the session counter, never from the
/// database, so every backend allocates them the same way.
pub(crate) fn next_run_ordinal(tx: &Connection, session: &str) -> Result<i64, StateError> {
    tx.execute(
        "UPDATE ef_sessions SET run_ordinal=run_ordinal+1 WHERE id=?1 AND deleted_at_ms IS NULL",
        [session],
    )
    .map_err(crate::schema::sql)?;
    tx.query_row(
        "SELECT run_ordinal FROM ef_sessions WHERE id=?1 AND deleted_at_ms IS NULL",
        [session],
        |row| row.get(0),
    )
    .map_err(crate::schema::sql)
}

pub(crate) fn is_active(status: &str) -> bool {
    matches!(status, RUNNING | WAITING)
}
pub(crate) fn is_terminal(status: &str) -> bool {
    matches!(status, COMPLETED | CANCELLED | FAILED | EXHAUSTED)
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<String, StateError> {
    serde_json::to_string(value)
        .map_err(|_| StateError::Invalid("record cannot be serialized".into()))
}
pub(crate) fn decode<T: DeserializeOwned>(value: impl AsRef<str>) -> Result<T, StateError> {
    serde_json::from_str(value.as_ref()).map_err(|_| corrupt("stored record"))
}
/// Enum columns hold their SCREAMING_SNAKE_CASE serde name without quotes.
pub(crate) fn encode_enum<T: Serialize>(value: &T) -> Result<String, StateError> {
    Ok(encode(value)?.trim_matches('"').to_owned())
}
pub(crate) fn decode_enum<T: DeserializeOwned>(value: String) -> Result<T, StateError> {
    decode(format!("\"{value}\""))
}
pub(crate) fn corrupt(what: &str) -> StateError {
    StateError::Invalid(format!("{what} is corrupt"))
}
pub(crate) fn unsigned(value: i64) -> Result<u64, StateError> {
    u64::try_from(value).map_err(|_| corrupt("stored timestamp"))
}
pub(crate) fn signed(value: u64) -> Result<i64, StateError> {
    i64::try_from(value).map_err(|_| StateError::Invalid("timestamp exceeds storage range".into()))
}
pub(crate) fn optional_signed(value: Option<u64>) -> Result<Option<i64>, StateError> {
    value.map(signed).transpose()
}

pub(crate) const RUN_COLUMNS: &str = "ordinal,id,session_id,owner_session_id,root_run_id,parent_run_id,goal_id,scope,branch,kind,status,lease_owner,lease_generation,lease_until_ms,error,result_json,host_metadata_json,started_at_ms,finished_at_ms,deleted_at_ms";

#[derive(Debug, Clone)]
pub(crate) struct RunRow {
    pub ordinal: i64,
    pub id: String,
    pub session_id: String,
    pub owner_session_id: String,
    pub root_run_id: String,
    pub parent_run_id: Option<String>,
    pub goal_id: Option<String>,
    pub scope: String,
    pub branch: String,
    pub kind: String,
    pub status: String,
    pub lease_owner: Option<String>,
    pub lease_generation: u64,
    pub lease_until_ms: u64,
    pub error: Option<String>,
    pub result_json: Option<String>,
    pub host_metadata_json: Option<String>,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
    /// Turn tombstone; readers filter it in SQL.
    #[allow(dead_code)]
    pub deleted_at_ms: Option<u64>,
}
impl FromRow for RunRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            ordinal: row.get(0)?,
            id: row.get(1)?,
            session_id: row.get(2)?,
            owner_session_id: row.get(3)?,
            root_run_id: row.get(4)?,
            parent_run_id: row.get(5)?,
            goal_id: row.get(6)?,
            scope: row.get(7)?,
            branch: row.get(8)?,
            kind: row.get(9)?,
            status: row.get(10)?,
            lease_owner: row.get(11)?,
            lease_generation: row.get(12)?,
            lease_until_ms: row.get(13)?,
            error: row.get(14)?,
            result_json: row.get(15)?,
            host_metadata_json: row.get(16)?,
            started_at_ms: row.get(17)?,
            finished_at_ms: row.get(18)?,
            deleted_at_ms: row.get(19)?,
        })
    }
}
impl RunRow {
    pub(crate) fn parse_id(&self) -> Result<RunId, StateError> {
        RunId::parse_str(&self.id).map_err(|_| corrupt("stored run ID"))
    }
    pub(crate) fn parent(&self) -> Result<Option<RunId>, StateError> {
        self.parent_run_id
            .as_deref()
            .map(RunId::parse_str)
            .transpose()
            .map_err(|_| corrupt("stored run ID"))
    }
    pub(crate) fn root(&self) -> Result<RunId, StateError> {
        RunId::parse_str(&self.root_run_id).map_err(|_| corrupt("stored run ID"))
    }
    pub(crate) fn history(&self) -> Result<HistoryRun, StateError> {
        Ok(HistoryRun {
            id: self.parse_id()?,
            session_id: self.session_id.clone(),
            parent_run_id: self.parent()?,
            root_run_id: self.root()?,
            status: to_history(&self.status)?,
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            error: self.error.clone(),
        })
    }
    pub(crate) fn managed(&self) -> Result<ManagedRun, StateError> {
        Ok(ManagedRun {
            id: self.parse_id()?,
            session_id: self.session_id.clone(),
            execution_scope: self.scope.clone(),
            conversation_branch: self.branch.clone(),
            parent_run_id: self.parent()?,
            root_run_id: self.root()?,
            goal_id: self.goal_id.clone(),
            kind: self.kind.clone(),
            status: to_managed(&self.status)?,
            result: self.result_json.as_deref().map(decode).transpose()?,
            error: self.error.clone(),
            host_metadata: self.host_metadata()?,
            started_at_ms: self.started_at_ms,
            finished_at_ms: self.finished_at_ms,
            lease_until_ms: self.lease_until_ms,
        })
    }
    /// Host metadata of runs that were registered without a checkpoint.
    pub(crate) fn host_metadata(&self) -> Result<RunHostMetadata, StateError> {
        Ok(self
            .host_metadata_json
            .as_deref()
            .map(decode)
            .transpose()?
            .unwrap_or_default())
    }
}

pub(crate) fn load_run(c: &Connection, id: RunId) -> Result<RunRow, StateError> {
    c.query_row(
        &format!("SELECT {RUN_COLUMNS} FROM ef_runs WHERE id=?1"),
        [id.to_string()],
        RunRow::from_row,
    )
    .optional()
    .map_err(crate::schema::sql)?
    .ok_or(StateError::NotFound)
}

/// A live managed run holds the scope: a running run with an unexpired lease
/// (admission or checkpoint) or a run waiting for input.
pub(crate) fn busy(
    c: &Connection,
    session: &str,
    owner: Option<&str>,
    now: u64,
) -> Result<bool, StateError> {
    let occupied: bool = c
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM ef_runs WHERE (session_id=?1 OR (?2 IS NOT NULL AND owner_session_id=?2)) AND ((status='RUNNING' AND lease_until_ms>?3) OR status='WAITING'))",
            rusqlite::params![session, owner, signed(now)?],
            |row| row.get(0),
        )
        .map_err(crate::schema::sql)?;
    if occupied {
        return Ok(true);
    }
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM ef_branches WHERE session_id=?1 AND lease_owner IS NOT NULL AND lease_until_ms>?2)",
        rusqlite::params![session, signed(now)?],
        |row| row.get(0),
    )
    .map_err(crate::schema::sql)
}
