//! Persistent append-only conversations projected from `ef_messages`. Framework
//! loops write messages through `StateStore::commit`; other writers append
//! through an exclusive, renewable `ef_branches` lease, and every reader sees
//! the same provider-private context projection.
use crate::SqliteDatabase as Connection;
use crate::runs::FromRow;
use crate::{
    database::begin,
    lifecycle, schema,
    state::{bump_versions, records},
};
use async_trait::async_trait;
use eliteforge_agent_core::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use tokio_rusqlite::rusqlite::{self, OptionalExtension};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct SqliteConversationOptions {
    pub max_sessions: usize,
    pub max_messages: usize,
    pub max_bytes: usize,
    /// Optional idle retention: zero disables expiry (the default). With a
    /// positive TTL, branches without messages expire on a later open.
    pub session_ttl: Duration,
    pub lease_duration: Duration,
    pub max_pending_operations: usize,
}
impl Default for SqliteConversationOptions {
    fn default() -> Self {
        Self {
            max_sessions: 1024,
            max_messages: 2048,
            max_bytes: 16 * 1024 * 1024,
            session_ttl: Duration::ZERO,
            lease_duration: Duration::from_secs(30),
            max_pending_operations: 64,
        }
    }
}
fn options_valid(options: &SqliteConversationOptions) -> bool {
    ![
        options.max_sessions,
        options.max_messages,
        options.max_bytes,
        options.max_pending_operations,
    ]
    .contains(&0)
        && options.max_pending_operations <= Semaphore::MAX_PERMITS
        && options.lease_duration >= Duration::from_millis(30)
        && options.lease_duration.as_millis() <= i64::MAX as u128
        && options.session_ttl.as_millis() <= i64::MAX as u128
}

#[derive(Clone)]
pub struct SqliteConversationStore {
    connection: Connection,
    options: SqliteConversationOptions,
    admission: Arc<Semaphore>,
    shutdown: CancellationToken,
}
impl SqliteConversationStore {
    pub async fn open(
        path: impl AsRef<Path>,
        options: SqliteConversationOptions,
    ) -> Result<Self, ConversationError> {
        if !options_valid(&options) {
            return Err(invalid("invalid conversation limits or lease duration"));
        }
        let connection = Connection::open(path).await.map_err(db_error)?;
        Self::with_database(connection, options).await
    }
    pub async fn with_database(
        connection: Connection,
        options: SqliteConversationOptions,
    ) -> Result<Self, ConversationError> {
        if !options_valid(&options) {
            return Err(invalid("invalid conversation limits or lease duration"));
        }
        connection
            .call(|connection| -> Result<(), ConversationError> {
                connection
                    .busy_timeout(Duration::from_secs(5))
                    .map_err(db_error)?;
                schema::initialize(connection).map_err(|e| invalid(&e.to_string()))
            })
            .await
            .map_err(worker_error)?;
        Ok(Self {
            connection,
            admission: Arc::new(Semaphore::new(options.max_pending_operations)),
            options,
            shutdown: CancellationToken::new(),
        })
    }
    /// The host closes active Agents/sessions before closing their shared store.
    pub async fn close(&self) -> Result<(), ConversationError> {
        self.shutdown.cancel();
        self.admission.close();
        Ok(())
    }
    async fn execute<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection) -> Result<T, ConversationError> + Send + 'static,
    ) -> Result<T, ConversationError> {
        let permit = self
            .admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| invalid("conversation database closed"))?;
        self.connection
            .call(move |connection| {
                let _permit = permit;
                f(connection)
            })
            .await
            .map_err(worker_error)
    }
    async fn release(&self, key: ConversationKey, owner: String) -> Result<(), ConversationError> {
        self.execute(move |connection| {
            connection
                .execute(
                    "UPDATE ef_branches SET lease_owner=NULL,lease_until_ms=0,accessed_at_ms=?3 WHERE session_id=?1 AND branch=?2 AND lease_owner=?4",
                    rusqlite::params![key.session_id, key.branch, now_ms()?, owner],
                )
                .map_err(db_error)?;
            Ok(())
        })
        .await
    }
}

/// Decode each in-context message, then after a carrier message emit one
/// `Role::Tool` message per top-level tool call of its step (by display
/// `message_id` for run-less records), ordered by position. Tool results are
/// prefetched for the whole branch in one query.
fn project(
    connection: &rusqlite::Connection,
    key: &ConversationKey,
    options: &SqliteConversationOptions,
) -> Result<Vec<Message>, ConversationError> {
    let (count, bytes): (i64, i64) = connection
        .query_row(
            "SELECT COUNT(*),COALESCE(SUM(length(CAST(model_context_json AS BLOB))+length(CAST(content_json AS BLOB))),0) FROM ef_messages WHERE session_id=?1 AND branch=?2 AND in_model_context=1",
            rusqlite::params![key.session_id, key.branch],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db_error)?;
    if count as u64 > options.max_messages as u64 || bytes as u64 > options.max_bytes as u64 {
        return Err(ConversationError::BudgetExceeded(
            "conversation exceeds its message or byte limit".into(),
        ));
    }
    let rows: Vec<crate::state::records::MessageRow> = {
        let mut statement = connection
            .prepare(&format!(
                "SELECT {} FROM ef_messages WHERE session_id=?1 AND branch=?2 AND in_model_context=1 ORDER BY seq",
                crate::state::records::MESSAGE_COLUMNS
            ))
            .map_err(db_error)?;
        statement
            .query_map(
                rusqlite::params![key.session_id, key.branch],
                crate::state::records::MessageRow::from_row,
            )
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?
    };
    // One query for every top-level call of the branch's runs.
    let runs: Vec<String> = rows
        .iter()
        .map(|row| row.message.history.run_id.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // Results keyed by (run, step); run-less records fall back to (run, message id).
    let mut results: BTreeMap<(String, String), Vec<Option<Message>>> = BTreeMap::new();
    if !runs.is_empty() {
        let placeholders = crate::schema::placeholders(runs.len());
        let columns = crate::state::records::TOOL_COLUMNS
            .split(',')
            .map(|c| format!("t.{c}"))
            .collect::<Vec<_>>()
            .join(",");
        let mut statement = connection
            .prepare(&format!(
                "SELECT {columns},p.call_id FROM ef_tool_calls t LEFT JOIN ef_tool_calls p ON p.id=t.batch_parent_id WHERE t.run_id IN ({placeholders}) AND t.batch_parent_id IS NULL ORDER BY t.run_id,t.position"
            ))
            .map_err(db_error)?;
        let rows = statement
            .query_map(
                rusqlite::params_from_iter(runs.iter().cloned()),
                crate::state::records::ToolRow::from_row,
            )
            .map_err(db_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_error)?;
        for row in rows {
            // Run-less records have no step; their results belong to the
            // message that issued them.
            let group_key = if row.record.step_id.is_empty() {
                row.record.message_id.clone()
            } else {
                row.record.step_id.clone()
            };
            results
                .entry((row.record.run_id.to_string(), group_key))
                .or_default()
                .push(row.model_result);
        }
    }
    let mut messages = Vec::new();
    for row in rows {
        let (run_id, step_id, id) = (
            row.message.history.run_id.to_string(),
            row.message.history.step_id.clone(),
            row.message.history.id.clone(),
        );
        let context = row.message.context;
        let has_calls = !context.tool_calls.is_empty();
        messages.push(context);
        if !has_calls {
            continue;
        }
        let step_key = (run_id.clone(), step_id.unwrap_or_default());
        let message_key = (run_id.clone(), id.clone());
        let calls = results.get(&step_key).or_else(|| results.get(&message_key));
        // Finished calls always project a result; a carrier whose calls have
        // no rows at all is corruption that validate_messages reports as an
        // unpaired call.
        for result in calls.iter().flat_map(|list| list.iter()).flatten() {
            messages.push(result.clone());
        }
    }
    validate_messages(&messages)?;
    Ok(messages)
}

/// `None` when the branch has never been written.
fn load_snapshot(
    connection: &rusqlite::Connection,
    key: &ConversationKey,
    owner: Option<&str>,
    options: &SqliteConversationOptions,
) -> Result<Option<ConversationSnapshot>, ConversationError> {
    let branch: Option<(String, Option<String>, i64)> = connection
        .query_row(
            "SELECT generation,lease_owner,lease_until_ms FROM ef_branches WHERE session_id=?1 AND branch=?2",
            rusqlite::params![key.session_id, key.branch],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    let Some((generation, lease_owner, lease_until)) = branch else {
        return Ok(None);
    };
    if let Some(owner) = owner
        && (lease_owner.as_deref() != Some(owner) || lease_until <= now_ms()?)
    {
        return Err(ConversationError::Conflict);
    }
    let messages = project(connection, key, options)?;
    if generation.is_empty() {
        return Err(invalid("persisted conversation version mismatch"));
    }
    Ok(Some(ConversationSnapshot::new(
        key.clone(),
        generation,
        messages,
    )))
}

#[async_trait]
impl ConversationStore for SqliteConversationStore {
    async fn history(
        &self,
        session_id: &str,
    ) -> Result<Vec<ConversationSnapshot>, ConversationError> {
        let session = session_id.to_owned();
        let options = self.options.clone();
        self.execute(move |connection| {
            let mut branches = BTreeSet::new();
            for sql in [
                "SELECT branch FROM ef_branches WHERE session_id=?1",
                "SELECT DISTINCT branch FROM ef_messages WHERE session_id=?1 AND in_model_context=1",
            ] {
                let mut query = connection.prepare(sql).map_err(db_error)?;
                let rows = query.query_map([&session], |r| r.get::<_, String>(0)).map_err(db_error)?;
                for branch in rows {
                    branches.insert(branch.map_err(db_error)?);
                }
            }
            let mut snapshots = Vec::new();
            for branch in branches {
                let key = ConversationKey { session_id: session.clone(), branch };
                if let Some(snapshot) = load_snapshot(connection, &key, None, &options)?
                    && !snapshot.messages.is_empty()
                {
                    snapshots.push(snapshot);
                }
            }
            Ok(snapshots)
        })
        .await
    }

    async fn snapshot(
        &self,
        key: &ConversationKey,
    ) -> Result<Option<ConversationSnapshot>, ConversationError> {
        key.validate()?;
        let key = key.clone();
        let options = self.options.clone();
        self.execute(move |connection| {
            Ok(load_snapshot(connection, &key, None, &options)?
                .filter(|snapshot| !snapshot.messages.is_empty()))
        })
        .await
    }

    async fn open(
        &self,
        session_id: &str,
    ) -> Result<Box<dyn ConversationSession>, ConversationError> {
        self.open_branch(&ConversationKey::new(session_id)).await
    }

    async fn open_branch(
        &self,
        key: &ConversationKey,
    ) -> Result<Box<dyn ConversationSession>, ConversationError> {
        key.validate()?;
        if key.session_id.len() > 512 || key.branch.len() > 2048 {
            return Err(invalid("conversation identity exceeds size limit"));
        }
        let key = key.clone();
        let owner = uuid::Uuid::new_v4().to_string();
        let options = self.options.clone();
        let key_for_open = key.clone();
        let owner_for_open = owner.clone();
        self.execute(move |connection| {
            let now = now_ms()?;
            let tx = begin(connection).map_err(db_error)?;
            lifecycle::ensure_session(&tx, &key_for_open.session_id)
                .map_err(|e| invalid(&e.to_string()))?;
            if !options.session_ttl.is_zero() {
                // Idle branches without messages expire; history stays.
                tx.execute(
                    "DELETE FROM ef_branches WHERE lease_until_ms<=?1 AND accessed_at_ms<=?2 AND NOT EXISTS(SELECT 1 FROM ef_messages m WHERE m.session_id=ef_branches.session_id AND m.branch=ef_branches.branch)",
                    rusqlite::params![now, now.saturating_sub(options.session_ttl.as_millis() as i64)],
                )
                .map_err(db_error)?;
            }
            let previous: Option<(Option<String>, i64)> = tx
                .query_row(
                    "SELECT lease_owner,lease_until_ms FROM ef_branches WHERE session_id=?1 AND branch=?2",
                    rusqlite::params![key_for_open.session_id, key_for_open.branch],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            if previous.as_ref().is_some_and(|(owner, expiry)| owner.is_some() && *expiry > now) {
                return Err(ConversationError::Conflict);
            }
            if previous.is_none() {
                let count: usize = tx
                    .query_row("SELECT count(*) FROM ef_branches", [], |r| r.get(0))
                    .map_err(db_error)?;
                if count >= options.max_sessions {
                    return Err(ConversationError::BudgetExceeded(
                        "persistent conversation count limit reached; expire or remove unused conversations".into(),
                    ));
                }
                tx.execute(
                    "INSERT INTO ef_branches(session_id,branch,generation,lease_owner,lease_until_ms,accessed_at_ms) VALUES (?1,?2,?3,NULL,0,?4)",
                    rusqlite::params![key_for_open.session_id, key_for_open.branch, uuid::Uuid::new_v4().to_string(), now],
                )
                .map_err(db_error)?;
            }
            tx.execute(
                "UPDATE ef_branches SET lease_owner=?3,lease_until_ms=?4,accessed_at_ms=?5 WHERE session_id=?1 AND branch=?2",
                rusqlite::params![
                    key_for_open.session_id,
                    key_for_open.branch,
                    owner_for_open,
                    now.saturating_add(options.lease_duration.as_millis() as i64),
                    now
                ],
            )
            .map_err(db_error)?;
            tx.commit().map_err(db_error)
        })
        .await?;
        let cancellation = self.shutdown.child_token();
        let session = SqliteConversationSession {
            store: self.clone(),
            key: key.clone(),
            owner: owner.clone(),
            cancellation: cancellation.clone(),
            finished: false,
        };
        let store = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(store.options.lease_duration / 3);
            interval.tick().await;
            loop {
                tokio::select! { biased; _ = cancellation.cancelled() => break, _ = interval.tick() => {} }
                let key = key.clone();
                let owner = owner.clone();
                let duration = store.options.lease_duration.as_millis() as i64;
                let renewed = store.execute(move |connection| {
                    let now = now_ms()?;
                    // Renewal changes only expiry, keeping the fencing owner stable.
                    Ok(connection
                        .execute(
                            "UPDATE ef_branches SET lease_until_ms=?4,accessed_at_ms=?5 WHERE session_id=?1 AND branch=?2 AND lease_owner=?3 AND lease_until_ms>?5",
                            rusqlite::params![key.session_id, key.branch, owner, now.saturating_add(duration), now],
                        )
                        .map_err(db_error)?
                        == 1)
                }).await;
                if !matches!(renewed, Ok(true)) {
                    cancellation.cancel();
                    break;
                }
            }
        });
        Ok(Box::new(session))
    }
}

struct SqliteConversationSession {
    store: SqliteConversationStore,
    key: ConversationKey,
    owner: String,
    cancellation: CancellationToken,
    finished: bool,
}
impl Drop for SqliteConversationSession {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if !self.finished
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let store = self.store.clone();
            let key = self.key.clone();
            let owner = self.owner.clone();
            runtime.spawn(async move {
                let _ = store.release(key, owner).await;
            });
        }
        // On hard process loss the lease expires; a stale owner can never append.
    }
}
impl SqliteConversationSession {
    fn ensure_active(&self) -> Result<(), ConversationError> {
        if self.finished || self.cancellation.is_cancelled() {
            Err(ConversationError::Conflict)
        } else {
            Ok(())
        }
    }
    async fn append_checked(
        &mut self,
        expected: Option<u64>,
        messages: &[Message],
    ) -> Result<(), ConversationError> {
        self.ensure_active()?;
        if messages.len() > self.store.options.max_messages {
            return Err(ConversationError::BudgetExceeded(
                "message count limit exceeded".into(),
            ));
        }
        let messages = messages.to_vec();
        let key = self.key.clone();
        let owner = self.owner.clone();
        let options = self.store.options.clone();
        self.store
            .execute(move |connection| {
                let tx = begin(connection).map_err(db_error)?;
                let mut projected = load_snapshot(&tx, &key, Some(&owner), &options)?
                    .ok_or(ConversationError::Conflict)?
                    .messages;
                if expected.is_some_and(|revision| revision != projected.len() as u64) {
                    return Err(ConversationError::Conflict);
                }
                if projected.len().saturating_add(messages.len()) > options.max_messages {
                    return Err(ConversationError::BudgetExceeded(
                        "message count limit exceeded".into(),
                    ));
                }
                projected.extend(messages.iter().cloned());
                validate_messages(&projected)?;
                let now = crate::long_term::now_ms()
                    .map_err(|_| invalid("invalid conversation clock"))?;
                for message in &messages {
                    let history = HistoryMessage {
                        id: RunId::new_v4().to_string(),
                        run_id: RunId::nil(),
                        step_id: None,
                        role: message.role,
                        phase: message.phase.clone(),
                        output_index: None,
                        provenance: message.provenance.clone(),
                        content: history_content(&message.content),
                        structured: message.structured.clone(),
                        status: HistoryStatus::Completed,
                        annotations: message.annotations.clone(),
                        requested_skills: Vec::new(),
                        created_at_ms: now,
                    };
                    records::insert_message(&tx, &history, message, &key.session_id, &key.branch)
                        .map_err(|e| invalid(&e.to_string()))?;
                }
                bump_versions(&tx, &key.session_id, true).map_err(|e| invalid(&e.to_string()))?;
                tx.commit().map_err(db_error)
            })
            .await
    }
}
#[async_trait]
impl ConversationSession for SqliteConversationSession {
    async fn snapshot(&mut self) -> Result<ConversationSnapshot, ConversationError> {
        self.ensure_active()?;
        let key = self.key.clone();
        let owner = self.owner.clone();
        let options = self.store.options.clone();
        self.store
            .execute(move |connection| {
                load_snapshot(connection, &key, Some(&owner), &options)?
                    .ok_or(ConversationError::Conflict)
            })
            .await
    }
    async fn append(&mut self, messages: &[Message]) -> Result<(), ConversationError> {
        self.append_checked(None, messages).await
    }
    async fn append_at(
        &mut self,
        revision: u64,
        messages: &[Message],
    ) -> Result<(), ConversationError> {
        self.append_checked(Some(revision), messages).await
    }
    async fn finish(&mut self, _: ConversationOutcome) -> Result<(), ConversationError> {
        self.cancellation.cancel();
        self.store
            .release(self.key.clone(), self.owner.clone())
            .await?;
        self.finished = true;
        Ok(())
    }
}

fn invalid(message: &str) -> ConversationError {
    ConversationError::Other(message.into())
}
fn db_error(error: rusqlite::Error) -> ConversationError {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => {
            invalid(&format!("SQLite error {:?}", failure.code))
        }
        other => invalid(&format!("SQLite operation failed: {other}")),
    }
}
fn worker_error(error: tokio_rusqlite::Error<ConversationError>) -> ConversationError {
    match error {
        tokio_rusqlite::Error::Error(error) => error,
        _ => invalid("SQLite conversation worker unavailable"),
    }
}
fn now_ms() -> Result<i64, ConversationError> {
    crate::long_term::now_ms()
        .map(|time| time as i64)
        .map_err(|_| invalid("invalid conversation clock"))
}

#[async_trait]
impl crate::extensions::SqliteExtensionHost for SqliteConversationStore {
    async fn prepare_extensions(
        &self,
        config: crate::extensions::ExtensionConfig,
    ) -> Result<crate::extensions::ExtensionReport, crate::extensions::ExtensionError> {
        self.execute(move |connection| Ok(config.prepare_connection(connection)))
            .await
            .map_err(|_| crate::extensions::ExtensionError::Worker)?
    }
}
