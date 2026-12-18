//! Framework core schema. Every relationship is a logical foreign key: no
//! `FOREIGN KEY`/`REFERENCES`, no triggers, no SQLite JSON functions and no
//! database clocks. Timestamps are integer milliseconds supplied by Rust and
//! every field that business SQL filters, sorts or joins on is a scalar column.
//! Cascades are explicit, transactional deletes inside this adapter.
use eliteforge_agent_core::StateError;
use rusqlite::Connection;

pub(crate) const CORE_SCHEMA_SCOPE: &str = "framework.core";
pub(crate) const CORE_SCHEMA_VERSION: i64 = 5;
pub(crate) const LONG_TERM_SCHEMA_SCOPE: &str = "long_term_memory";
pub(crate) const LONG_TERM_SCHEMA_VERSION: i64 = 1;

pub(crate) const SCHEMA_META: &str = "CREATE TABLE IF NOT EXISTS ef_schema_meta(
    scope TEXT PRIMARY KEY,
    version INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL)";

pub(crate) fn sql(error: rusqlite::Error) -> StateError {
    match error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            StateError::Conflict
        }
        _ => StateError::Backend(format!("SQLite operation failed: {error}")),
    }
}

pub(crate) fn worker(error: tokio_rusqlite::Error<StateError>) -> StateError {
    match error {
        tokio_rusqlite::Error::Error(error) => error,
        _ => StateError::Backend("SQLite worker unavailable".into()),
    }
}

/// Schema metadata replaces every `*_meta` table. A scope whose version is not
/// the current one makes the store unusable: there is no migration path.
pub(crate) fn ensure_version(c: &Connection, scope: &str, version: i64) -> Result<(), StateError> {
    c.execute(
        "INSERT INTO ef_schema_meta(scope,version,updated_at_ms) VALUES (?1,?2,?3)
         ON CONFLICT(scope) DO UPDATE SET updated_at_ms=excluded.updated_at_ms
         WHERE ef_schema_meta.version=excluded.version",
        rusqlite::params![scope, version, eliteforge_agent_core::unix_time_ms() as i64],
    )
    .map_err(sql)?;
    let stored: i64 = c
        .query_row(
            "SELECT version FROM ef_schema_meta WHERE scope=?1",
            [scope],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if stored != version {
        return Err(StateError::UnsupportedVersion);
    }
    Ok(())
}

/// Sessions, branches, runs, active checkpoints, steps, messages, tool calls,
/// interactions, context keys, summaries, artifacts and goals.
pub(crate) const CORE_TABLES: &str = "CREATE TABLE IF NOT EXISTS ef_sessions(
    id TEXT PRIMARY KEY,
    owner_session_id TEXT,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    revision INTEGER NOT NULL,
    history_version TEXT NOT NULL DEFAULT '0',
    context_revision INTEGER NOT NULL DEFAULT 0,
    metadata_json TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    deleted_at_ms INTEGER,
    -- Per-session counters allocate run/message order keys inside the
    -- writing transaction; no database-generated identities are used.
    run_ordinal INTEGER NOT NULL DEFAULT 0,
    message_seq INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS ef_sessions_owner ON ef_sessions(owner_session_id);
CREATE TABLE IF NOT EXISTS ef_session_kv(
    session_id TEXT NOT NULL,
    key TEXT NOT NULL,
    revision INTEGER NOT NULL,
    value_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY(session_id,key));
CREATE TABLE IF NOT EXISTS ef_branches(
    session_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    generation TEXT NOT NULL,
    lease_owner TEXT,
    lease_until_ms INTEGER NOT NULL DEFAULT 0,
    accessed_at_ms INTEGER NOT NULL,
    PRIMARY KEY(session_id,branch));
CREATE TABLE IF NOT EXISTS ef_runs(
    id TEXT PRIMARY KEY,
    ordinal INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    owner_session_id TEXT NOT NULL,
    root_run_id TEXT NOT NULL,
    parent_run_id TEXT,
    goal_id TEXT,
    scope TEXT NOT NULL,
    branch TEXT NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    lease_owner TEXT,
    lease_generation INTEGER NOT NULL DEFAULT 0,
    lease_until_ms INTEGER NOT NULL DEFAULT 0,
    error TEXT,
    result_json TEXT,
    host_metadata_json TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    deleted_at_ms INTEGER,
    UNIQUE(session_id,ordinal));
CREATE INDEX IF NOT EXISTS ef_runs_scope ON ef_runs(session_id,scope,status,lease_until_ms);
CREATE INDEX IF NOT EXISTS ef_runs_owner ON ef_runs(owner_session_id,status,lease_until_ms);
CREATE INDEX IF NOT EXISTS ef_runs_session_root ON ef_runs(session_id,root_run_id);
CREATE INDEX IF NOT EXISTS ef_runs_session_ordinal ON ef_runs(session_id,ordinal);
CREATE INDEX IF NOT EXISTS ef_runs_goal ON ef_runs(goal_id,id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_ef_runs_one_active_scope
    ON ef_runs(session_id,scope) WHERE status IN ('RUNNING','WAITING');
CREATE TABLE IF NOT EXISTS ef_run_checkpoints(
    run_id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    loop_id TEXT NOT NULL,
    loop_version INTEGER NOT NULL,
    capability_versions_json TEXT,
    state_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS ef_run_steps(
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    sequence INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    name TEXT NOT NULL,
    model_json TEXT,
    status TEXT NOT NULL,
    input_tokens INTEGER,
    output_tokens INTEGER,
    cached_input_tokens INTEGER,
    reasoning_tokens INTEGER,
    detail_json TEXT,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER);
CREATE INDEX IF NOT EXISTS ef_run_steps_order ON ef_run_steps(run_id,position);
CREATE INDEX IF NOT EXISTS ef_run_steps_session ON ef_run_steps(session_id);
CREATE TABLE IF NOT EXISTS ef_messages(
    id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    run_id TEXT NOT NULL,
    step_id TEXT,
    role TEXT NOT NULL,
    status TEXT NOT NULL,
    phase TEXT,
    output_group_id TEXT,
    output_index INTEGER,
    instruction_origin TEXT,
    content_json TEXT NOT NULL,
    reasoning_json TEXT,
    structured_json TEXT,
    annotations_json TEXT NOT NULL,
    requested_skills_json TEXT NOT NULL,
    provenance_json TEXT,
    model_context_json TEXT NOT NULL,
    in_model_context INTEGER NOT NULL DEFAULT 1,
    created_at_ms INTEGER NOT NULL,
    UNIQUE(session_id,branch,seq));
CREATE INDEX IF NOT EXISTS ef_messages_branch ON ef_messages(session_id,branch,seq);
CREATE INDEX IF NOT EXISTS ef_messages_run ON ef_messages(session_id,run_id);
CREATE INDEX IF NOT EXISTS ef_messages_step ON ef_messages(step_id);
CREATE INDEX IF NOT EXISTS ef_messages_context ON ef_messages(session_id,in_model_context);
CREATE TABLE IF NOT EXISTS ef_tool_calls(
    id TEXT PRIMARY KEY,
    run_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    batch_parent_id TEXT,
    batch_index INTEGER,
    batch_revision TEXT,
    call_id TEXT NOT NULL,
    tool_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    raw_call_name TEXT,
    raw_arguments_json TEXT,
    arguments_json TEXT NOT NULL,
    status TEXT NOT NULL,
    is_error INTEGER,
    result_content_json TEXT,
    result_structured_json TEXT,
    result_reference_json TEXT,
    model_result_override_json TEXT,
    -- 1: the model result equals the public projection (no override stored);
    -- 0: no model result yet, or an explicit override.
    model_result_public INTEGER NOT NULL DEFAULT 0,
    started_at_ms INTEGER,
    finished_at_ms INTEGER);
CREATE INDEX IF NOT EXISTS ef_tool_calls_order ON ef_tool_calls(run_id,message_id,position);
CREATE INDEX IF NOT EXISTS ef_tool_calls_message ON ef_tool_calls(message_id);
CREATE INDEX IF NOT EXISTS ef_tool_calls_session ON ef_tool_calls(session_id);
CREATE INDEX IF NOT EXISTS ef_tool_calls_batch ON ef_tool_calls(batch_parent_id);
CREATE TABLE IF NOT EXISTS ef_interactions(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    invocation_id TEXT,
    position INTEGER NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL,
    tool_call_json TEXT,
    prompt_json TEXT NOT NULL,
    response_schema_json TEXT NOT NULL,
    presentation_json TEXT,
    response_json TEXT,
    response_provenance_json TEXT,
    expires_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL,
    answered_at_ms INTEGER);
CREATE INDEX IF NOT EXISTS ef_interactions_session ON ef_interactions(session_id,answered_at_ms);
CREATE INDEX IF NOT EXISTS ef_interactions_run ON ef_interactions(run_id,position);
CREATE TABLE IF NOT EXISTS ef_context_summaries(
    session_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    profile_key TEXT NOT NULL,
    version TEXT NOT NULL,
    covered_through_seq INTEGER NOT NULL,
    summary_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY(session_id,branch,profile_key));
CREATE TABLE IF NOT EXISTS ef_artifacts(
    id TEXT PRIMARY KEY,
    size_bytes INTEGER NOT NULL,
    mime_type TEXT,
    owned INTEGER NOT NULL DEFAULT 0,
    pending_delete INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS ef_session_artifacts(
    session_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    PRIMARY KEY(session_id,artifact_id));
CREATE INDEX IF NOT EXISTS ef_session_artifacts_artifact ON ef_session_artifacts(artifact_id);
-- Session-scoped automatic offloads (tool output overflow). Ordinals are
-- allocated inside the writing transaction; FIFO eviction reads this index.
CREATE TABLE IF NOT EXISTS ef_session_auto_artifacts(
    session_id TEXT NOT NULL,
    artifact_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY(session_id,artifact_id),
    UNIQUE(session_id,ordinal));
CREATE INDEX IF NOT EXISTS ef_session_auto_artifacts_order
    ON ef_session_auto_artifacts(session_id,ordinal);
CREATE TABLE IF NOT EXISTS ef_goals(
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    status TEXT NOT NULL,
    record TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS ef_goals_session ON ef_goals(session_id);
CREATE UNIQUE INDEX IF NOT EXISTS ef_one_open_goal
    ON ef_goals(session_id) WHERE status IN ('ACTIVE','PAUSED','BLOCKED');
CREATE TABLE IF NOT EXISTS ef_goal_criteria(
    goal_id TEXT NOT NULL,
    id TEXT NOT NULL,
    position INTEGER NOT NULL,
    record TEXT NOT NULL,
    PRIMARY KEY(goal_id,id));
CREATE TABLE IF NOT EXISTS ef_goal_judgments(
    goal_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    judged_at_ms INTEGER NOT NULL,
    PRIMARY KEY(goal_id,run_id));";

/// Every table a session owns, with the column carrying its session identity.
/// Child sessions (`owner_session_id`) join their owner's deletion boundary.
pub(crate) const SESSION_TABLES: &[(&str, &str)] = &[
    ("ef_runs", "session_id"),
    ("ef_run_steps", "session_id"),
    ("ef_messages", "session_id"),
    ("ef_tool_calls", "session_id"),
    ("ef_interactions", "session_id"),
    ("ef_context_summaries", "session_id"),
    ("ef_session_kv", "session_id"),
    ("ef_branches", "session_id"),
    ("ef_goals", "session_id"),
    ("ef_session_auto_artifacts", "session_id"),
];

/// Idempotent DDL plus the version fence. Runs inside the caller's transaction
/// when one is active, so a shared database converges in one step.
pub(crate) fn initialize(c: &Connection) -> Result<(), StateError> {
    c.execute_batch(SCHEMA_META).map_err(sql)?;
    c.execute_batch(CORE_TABLES).map_err(sql)?;
    ensure_version(c, CORE_SCHEMA_SCOPE, CORE_SCHEMA_VERSION)
}

/// Expand a dynamic `IN (?, ?, ...)` list. Callers bind the values with
/// `params_from_iter`; the placeholder text never carries data.
pub(crate) fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}
