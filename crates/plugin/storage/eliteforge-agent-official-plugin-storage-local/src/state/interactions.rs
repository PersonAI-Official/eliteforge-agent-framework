//! `InteractionStore` on the shared `ef_interactions` row: the public
//! `HistoryInteraction` of a run and the host's `InteractionRecord` are two
//! projections of one record. Answers are owned here and never reopened.
use super::*;
use crate::state::records::{ANSWERED, CLOSED, PENDING};
use rusqlite::OptionalExtension;
use serde::Serialize;

/// Terminal runs keep their interactions auditable but closed.
pub(super) fn close_run(
    connection: &rusqlite::Connection,
    session: &str,
    run: RunId,
) -> Result<(), StateError> {
    connection
        .execute(
            "UPDATE ef_interactions SET status=?3 WHERE session_id=?1 AND run_id=?2 AND status=?4 AND answered_at_ms IS NULL",
            rusqlite::params![session, run.to_string(), CLOSED, PENDING],
        )
        .map_err(schema::sql)?;
    Ok(())
}

fn load_row(
    connection: &rusqlite::Connection,
    session: &str,
    id: RunId,
) -> Result<records::InteractionRow, StateError> {
    connection
        .query_row(
            &format!(
                "SELECT {} FROM ef_interactions WHERE id=?1 AND session_id=?2",
                records::INTERACTION_COLUMNS
            ),
            rusqlite::params![id.to_string(), session],
            records::InteractionRow::from_row,
        )
        .optional()
        .map_err(schema::sql)?
        .ok_or(StateError::NotFound)
}

/// Reusing an identity with a different owner or prompt fails. The committed
/// public record of an interaction carries no provider call; publication is
/// what binds that call, once, and a different call never replaces a bound one.
fn same_request(old: &records::InteractionRow, new: records::InteractionRow) -> bool {
    old.run_id == new.run_id
        && old.invocation_id == new.invocation_id
        && old.prompt == new.prompt
        && old.response_schema == new.response_schema
        && old.presentation == new.presentation
        && old.expires_at_ms == new.expires_at_ms
}

/// Bind the originating provider call to an interaction that has none yet.
fn bind_tool_call(
    tx: &rusqlite::Connection,
    id: RunId,
    session: &str,
    call: &ToolCall,
) -> Result<(), StateError> {
    let changed = tx
        .execute(
            "UPDATE ef_interactions SET tool_call_json=?3 WHERE id=?1 AND session_id=?2 AND tool_call_json IS NULL",
            rusqlite::params![id.to_string(), session, json_of(Some(call))?],
        )
        .map_err(database_error)?;
    if changed != 1 {
        return Err(StateError::Conflict);
    }
    Ok(())
}

#[async_trait]
impl InteractionStore for SqliteStateStore {
    async fn publish(&self, record: &InteractionRecord) -> Result<(), StateError> {
        self.publish_many(std::slice::from_ref(record)).await
    }

    async fn publish_many(&self, records: &[InteractionRecord]) -> Result<(), StateError> {
        if records.is_empty() {
            return Ok(());
        }
        let max = self.max_checkpoint_bytes;
        let mut rows = Vec::with_capacity(records.len());
        for record in records {
            if record.request.id.is_nil()
                || record.run_id.is_nil()
                || record.session_id.trim().is_empty()
                || record.response.is_some()
                || record.response_provenance.is_some()
                || record.answered_at_unix_ms.is_some()
            {
                return Err(StateError::Invalid("invalid pending interaction".into()));
            }
            compile_response_schema(&record.request.response_schema)
                .map_err(|_| StateError::Invalid("invalid interaction schema".into()))?;
            if let InteractionKind::Approval { invocation_id } = record.request.kind
                && record
                    .tool_call
                    .as_ref()
                    .is_none_or(|call| call.invocation_id != invocation_id)
            {
                return Err(StateError::Invalid(
                    "approval must bind the original tool invocation".into(),
                ));
            }
            let row = records::InteractionRow::from_record(record);
            if encode(&row.record())?.len() > max {
                return Err(StateError::Invalid(
                    "interaction exceeds storage limit".into(),
                ));
            }
            rows.push(row);
        }
        let now = unix_time_ms();
        let sessions: Vec<String> = rows
            .iter()
            .map(|row| row.session_id.clone())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        self.execute(move |connection| {
            let tx = begin(connection).map_err(database_error)?;
            for mut row in rows {
                match load_row(&tx, &row.session_id, row.id).optional()? {
                    Some(old) if same_request(&old, row.clone()) => {
                        match (&old.tool_call, &row.tool_call) {
                            (None, Some(call)) => {
                                bind_tool_call(&tx, old.id, &old.session_id, call)?
                            }
                            (Some(bound), Some(call)) if bound != call => {
                                return Err(StateError::Conflict);
                            }
                            _ => {}
                        }
                        continue;
                    }
                    Some(_) => return Err(StateError::Conflict),
                    None => {}
                }
                // Late publications of terminal runs never reopen pending work.
                let closed = load_run(&tx, row.run_id)
                    .optional()?
                    .is_some_and(|run| !is_active(&run.status));
                if closed {
                    row.status = CLOSED.into();
                }
                row.position = connection_position(&tx, row.run_id)?;
                row.created_at_ms = now;
                let session = row.session_id.clone();
                row.write(&tx, &session, true)?;
            }
            for session in sessions {
                bump_versions(&tx, &session, false)?;
            }
            tx.commit().map_err(database_error)
        })
        .await
    }

    async fn get(&self, session: &str, id: RunId) -> Result<InteractionRecord, StateError> {
        let (session, max) = (session.to_owned(), self.max_checkpoint_bytes);
        self.execute_read(move |connection| {
            let row = load_row(connection, &session, id)?;
            bounded(connection, row, max)
        })
        .await
    }

    async fn get_many(
        &self,
        session: &str,
        ids: &[RunId],
    ) -> Result<Vec<InteractionRecord>, StateError> {
        self.find_many(session, ids)
            .await?
            .into_iter()
            .map(|record| record.ok_or(StateError::NotFound))
            .collect()
    }

    async fn find_many(
        &self,
        session: &str,
        ids: &[RunId],
    ) -> Result<Vec<Option<InteractionRecord>>, StateError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let session = session.to_owned();
        let ids = ids.to_vec();
        let max = self.max_checkpoint_bytes;
        self.execute_read(move |connection| {
            let found = rows_by_ids(connection, &session, &ids)?;
            found
                .into_iter()
                .map(|row| row.map(|row| bounded(connection, row, max)).transpose())
                .collect()
        })
        .await
    }

    async fn close_run(&self, session: &str, run: RunId) -> Result<(), StateError> {
        let session = session.to_owned();
        self.execute(move |connection| close_run(connection, &session, run))
            .await
    }

    async fn pending(&self, session: &str) -> Result<Vec<InteractionRecord>, StateError> {
        let session = session.to_owned();
        let max = self.max_checkpoint_bytes;
        self.execute_read(move |connection| {
            let mut query = connection
                .prepare(&format!(
                    "SELECT {} FROM ef_interactions i JOIN ef_runs r ON r.id=i.run_id WHERE i.session_id=?1 AND i.status=?2 AND i.answered_at_ms IS NULL AND r.status IN ('RUNNING','WAITING') AND r.deleted_at_ms IS NULL ORDER BY i.created_at_ms,i.id LIMIT 1025",
                    records::qualify("i", records::INTERACTION_COLUMNS)
                ))
                .map_err(schema::sql)?;
            let rows = query
                .query_map(rusqlite::params![session, PENDING], records::InteractionRow::from_row)
                .map_err(schema::sql)?
                .map(|row| row.map_err(schema::sql))
                .collect::<Result<Vec<_>, _>>()?;
            let mut result = Vec::new();
            let mut bytes = 0usize;
            for row in rows {
                let record = bounded(connection, row, max)?;
                bytes = bytes.saturating_add(encode(&record)?.len());
                if bytes > max || result.len() >= 1024 {
                    return Err(StateError::Invalid("pending interactions exceed query limit".into()));
                }
                result.push(record);
            }
            Ok(result)
        })
        .await
    }

    async fn answer(
        &self,
        session: &str,
        response: &InteractionResponse,
    ) -> Result<InteractionRecord, AgentError> {
        self.answer_with_provenance(session, response, None).await
    }

    async fn answer_with_provenance(
        &self,
        session: &str,
        response: &InteractionResponse,
        provenance: Option<&MessageProvenance>,
    ) -> Result<InteractionRecord, AgentError> {
        let (session, response, provenance) =
            (session.to_owned(), response.clone(), provenance.cloned());
        let max = self.max_checkpoint_bytes;
        // Validation and the pending -> answered transition share one write transaction.
        let record = self
            .execute(move |connection| {
                let tx = begin(connection).map_err(database_error)?;
                let mut row = load_row(&tx, &session, response.interaction_id)?;
                bounded(&tx, row.clone(), max)?;
                let now = unix_time_ms();
                let previous_answered_at = row.answered_at_ms;
                if let Some(previous) = &row.response {
                    if *previous != response.value
                        || (provenance.is_some()
                            && row.response_provenance.is_some()
                            && provenance != row.response_provenance)
                    {
                        return Err(StateError::Conflict);
                    }
                    if provenance.is_none() || row.response_provenance.is_some() {
                        // Identical answers are idempotent.
                        return Ok(row.record());
                    }
                    // A first-time sender attribution is filled once.
                } else {
                    if row.status == CLOSED {
                        return Err(StateError::Invalid("interaction run is terminal".into()));
                    }
                    let request = row.record().request;
                    request
                        .validate_response(&response, now)
                        .map_err(|_| StateError::Invalid("answer does not match the pending request or it has expired".into()))?;
                    row.response = Some(response.value.clone());
                    row.status = ANSWERED.into();
                    row.answered_at_ms = Some(now);
                }
                row.response_provenance = provenance;
                let provenance_json = json_of(row.response_provenance.as_ref())?;
                let response_json = json_of(row.response.as_ref())?;
                let changed = tx
                    .execute(
                        "UPDATE ef_interactions SET status=?3,response_json=?4,response_provenance_json=?5,answered_at_ms=?6 WHERE id=?1 AND session_id=?2 AND answered_at_ms IS ?7",
                        rusqlite::params![
                            row.id.to_string(),
                            session,
                            row.status,
                            response_json,
                            provenance_json,
                            optional_signed(row.answered_at_ms)?,
                            optional_signed(previous_answered_at)?
                        ],
                    )
                    .map_err(database_error)?;
                if changed != 1 {
                    return Err(StateError::Conflict);
                }
                bump_versions(&tx, &session, false)?;
                tx.commit().map_err(database_error)?;
                Ok(row.record())
            })
            .await?;
        Ok(record)
    }
}

fn json_of(value: Option<&impl Serialize>) -> Result<Option<String>, StateError> {
    value.map(encode).transpose()
}
fn connection_position(connection: &rusqlite::Connection, run: RunId) -> Result<i64, StateError> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(position),-1)+1 FROM ef_interactions WHERE run_id=?1",
            [run.to_string()],
            |row| row.get(0),
        )
        .map_err(schema::sql)
}
fn bounded(
    connection: &rusqlite::Connection,
    row: records::InteractionRow,
    max: usize,
) -> Result<InteractionRecord, StateError> {
    let _ = connection;
    let record = row.record();
    if encode(&record)?.len() > max {
        return Err(StateError::Invalid(
            "stored interaction exceeds size limit".into(),
        ));
    }
    Ok(record)
}
/// Selected rows keyed by id, in the caller's order.
fn rows_by_ids(
    connection: &rusqlite::Connection,
    session: &str,
    ids: &[RunId],
) -> Result<Vec<Option<records::InteractionRow>>, StateError> {
    let unique: Vec<String> = {
        let mut seen = std::collections::HashSet::new();
        ids.iter()
            .map(|id| id.to_string())
            .filter(|id| seen.insert(id.clone()))
            .collect()
    };
    let found: std::collections::HashMap<String, records::InteractionRow> = {
        let mut query = connection
            .prepare(&format!(
                "SELECT {} FROM ef_interactions WHERE session_id=?1 AND id IN ({})",
                records::INTERACTION_COLUMNS,
                schema::placeholders(unique.len())
            ))
            .map_err(schema::sql)?;
        let rows = query
            .query_map(
                rusqlite::params_from_iter(
                    std::iter::once(session.to_owned()).chain(unique.iter().cloned()),
                ),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        records::InteractionRow::from_row(row)?,
                    ))
                },
            )
            .map_err(schema::sql)?;
        rows.map(|row| row.map_err(schema::sql))
            .collect::<Result<_, _>>()?
    };
    Ok(ids
        .iter()
        .map(|id| found.get(&id.to_string()).cloned())
        .collect())
}
