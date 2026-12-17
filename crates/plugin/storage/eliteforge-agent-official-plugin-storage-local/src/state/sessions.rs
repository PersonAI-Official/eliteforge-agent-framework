//! Session deletion: one transaction removes every row the session and its
//! owned child sessions own, following each logical foreign key explicitly.
use super::*;
use rusqlite::{Connection, params_from_iter};

fn in_list(column: &str, count: usize) -> String {
    format!("{column} IN ({})", schema::placeholders(count))
}
fn owned_sessions(tx: &Connection, root: &str) -> Result<Vec<String>, StateError> {
    let mut identities = vec![root.to_owned()];
    let mut frontier = vec![root.to_owned()];
    while !frontier.is_empty() {
        let children: Vec<String> = {
            let mut query = tx
                .prepare(&format!(
                    "SELECT id FROM ef_sessions WHERE deleted_at_ms IS NULL AND {}",
                    in_list("owner_session_id", frontier.len())
                ))
                .map_err(schema::sql)?;
            let rows = query
                .query_map(params_from_iter(frontier.iter().cloned()), |row| {
                    row.get::<_, String>(0)
                })
                .map_err(schema::sql)?;
            rows.map(|row| row.map_err(schema::sql))
                .collect::<Result<_, _>>()?
        };
        frontier = children
            .into_iter()
            .filter(|id| !identities.contains(id))
            .collect();
        identities.extend(frontier.iter().cloned());
    }
    Ok(identities)
}

fn delete(tx: &Connection, root: &str) -> Result<bool, StateError> {
    let now = unix_time_ms();
    // Already deleted (or never existed): nothing to do, tombstone stays.
    if crate::lifecycle::session_row(tx, root).is_err() {
        return Ok(false);
    }
    let identities = owned_sessions(tx, root)?;
    let leases: bool = tx
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM ef_branches WHERE {} AND lease_owner IS NOT NULL AND lease_until_ms>?{})",
                in_list("session_id", identities.len()),
                identities.len() + 1
            ),
            params_from_iter(
                identities.iter().map(|id| rusqlite::types::Value::Text(id.clone())).chain(std::iter::once(rusqlite::types::Value::Integer(signed(now)?))),
            ),
            |row| row.get(0),
        )
        .map_err(schema::sql)?;
    let list = in_list("session_id", identities.len());
    let owners = in_list("owner_session_id", identities.len());
    let runs_active: bool = tx
        .query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM ef_runs r WHERE (r.{list} OR r.{owners}) AND ((r.status='RUNNING' AND r.lease_until_ms>?{}) OR r.status='WAITING'))",
                identities.len() * 2 + 1
            ),
            params_from_iter(
                identities
                    .iter()
                    .cloned()
                    .chain(identities.iter().cloned())
                    .map(rusqlite::types::Value::Text)
                    .chain(std::iter::once(rusqlite::types::Value::Integer(signed(now)?))),
            ),
            |row| row.get(0),
        )
        .map_err(schema::sql)?;
    if leases || runs_active {
        return Err(StateError::Busy);
    }
    let goals: Vec<String> = {
        let mut query = tx
            .prepare(&format!(
                "SELECT id FROM ef_goals WHERE {}",
                in_list("session_id", identities.len())
            ))
            .map_err(schema::sql)?;
        let rows = query
            .query_map(params_from_iter(identities.iter().cloned()), |row| {
                row.get::<_, String>(0)
            })
            .map_err(schema::sql)?;
        rows.map(|row| row.map_err(schema::sql))
            .collect::<Result<_, _>>()?
    };
    if !goals.is_empty() {
        for table in ["ef_goal_judgments", "ef_goal_criteria"] {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE {}",
                    in_list("goal_id", goals.len())
                ),
                params_from_iter(goals.iter().cloned()),
            )
            .map_err(schema::sql)?;
        }
    }
    let runs: Vec<String> = {
        let mut query = tx
            .prepare(&format!(
                "SELECT id FROM ef_runs WHERE {} OR {}",
                in_list("session_id", identities.len()),
                in_list("owner_session_id", identities.len())
            ))
            .map_err(schema::sql)?;
        let rows = query
            .query_map(
                params_from_iter(identities.iter().cloned().chain(identities.iter().cloned())),
                |row| row.get::<_, String>(0),
            )
            .map_err(schema::sql)?;
        rows.map(|row| row.map_err(schema::sql))
            .collect::<Result<_, _>>()?
    };
    if !runs.is_empty() {
        tx.execute(
            &format!(
                "DELETE FROM ef_run_checkpoints WHERE {}",
                in_list("run_id", runs.len())
            ),
            params_from_iter(runs.iter().cloned()),
        )
        .map_err(schema::sql)?;
    }
    // Owned artifacts lose their final reference here and queue file cleanup.
    tx.execute(
        &format!(
            "DELETE FROM ef_session_artifacts WHERE {}",
            in_list("session_id", identities.len())
        ),
        params_from_iter(identities.iter().cloned()),
    )
    .map_err(schema::sql)?;
    tx.execute(
        "UPDATE ef_artifacts SET owned=0,pending_delete=1 WHERE owned=1 AND pending_delete=0 AND NOT EXISTS(SELECT 1 FROM ef_session_artifacts WHERE artifact_id=ef_artifacts.id)",
        [],
    )
    .map_err(schema::sql)?;
    for (table, column) in schema::SESSION_TABLES {
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE {}",
                in_list(column, identities.len())
            ),
            params_from_iter(identities.iter().cloned()),
        )
        .map_err(schema::sql)?;
    }
    // The identity stays as a tombstone: late writers see Conflict instead of
    // resurrecting the session, and personal data is gone.
    // Explicit indices: bare `?` after a numbered one would be auto-assigned
    // past it, so the identity list is numbered too.
    let id_list = format!(
        "id IN ({})",
        (1..=identities.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    tx.execute(
        &format!(
            "UPDATE ef_sessions SET title='',owner_session_id=NULL,metadata_json=NULL,status='DELETED',revision=revision+1,history_version=?{},context_revision=context_revision+1,updated_at_ms=?{},deleted_at_ms=?{} WHERE {}",
            identities.len() + 1,
            identities.len() + 2,
            identities.len() + 3,
            id_list
        ),
        params_from_iter(
            identities
                .iter()
                .cloned()
                .map(rusqlite::types::Value::Text)
                .chain([
                    rusqlite::types::Value::Text(RunId::new_v4().to_string()),
                    rusqlite::types::Value::Integer(signed(now)?),
                    rusqlite::types::Value::Integer(signed(now)?),
                ]),
        ),
    )
    .map_err(schema::sql)?;
    Ok(true)
}

#[async_trait]
impl SessionStore for SqliteStateStore {
    async fn delete_session(&self, session_id: &str) -> Result<bool, StateError> {
        if session_id.trim().is_empty() {
            return Err(StateError::Invalid("session ID must be nonempty".into()));
        }
        let session_id = session_id.to_owned();
        // One transaction per session: a failure rolls back only this
        // identity, while the batch caller continues with the remaining IDs.
        let removed = self
            .execute(move |connection| {
                let tx = begin(connection).map_err(database_error)?;
                let removed = delete(&tx, &session_id)?;
                tx.commit().map_err(database_error)?;
                Ok(removed)
            })
            .await?;
        let store = self.clone();
        self.connection.after_commit(async move {
            store.cleanup_artifacts().await;
        });
        Ok(removed)
    }
}

impl SqliteStateStore {
    pub(crate) async fn cleanup_artifacts(&self) {
        if let Some(files) = &self.artifact_files {
            lifecycle::cleanup_artifacts(&self.connection, files).await;
        }
    }
}
