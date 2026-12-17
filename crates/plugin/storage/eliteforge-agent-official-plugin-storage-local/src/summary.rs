//! Versioned, derived conversation summaries. Source transcripts remain
//! authoritative. The summary key is normalized into scalar columns: the policy
//! profile (policy version, configuration digest, generation and block id)
//! forms one text key instead of a serialized JSON key.
use crate::SqliteDatabase as Connection;
use async_trait::async_trait;
use eliteforge_agent_core::ContextError;
use std::{path::Path, sync::Arc};
use tokio::sync::Semaphore;
use tokio_rusqlite::rusqlite::{OptionalExtension, params};

pub use eliteforge_agent_context_contracts::{
    ConversationSummary, SummaryKey, SummaryStore, VersionedSummary,
};

/// `policy_version`, `configuration_digest`, `generation`, `block_id`.
const PROFILE_SEPARATOR: &str = "\u{1f}";

#[derive(Debug, Clone)]
pub struct SummaryStoreOptions {
    pub max_records: usize,
    pub max_record_bytes: usize,
    pub max_pending_operations: usize,
}
impl Default for SummaryStoreOptions {
    fn default() -> Self {
        Self {
            max_records: 10_000,
            max_record_bytes: 64 * 1024,
            max_pending_operations: 64,
        }
    }
}
impl SummaryStoreOptions {
    fn validate(&self) -> Result<(), ContextError> {
        if self.max_records == 0
            || self.max_record_bytes == 0
            || self.max_pending_operations == 0
            || self.max_pending_operations > Semaphore::MAX_PERMITS
        {
            return Err(error("summary store limits must be positive"));
        }
        Ok(())
    }
}

struct Key {
    session_id: String,
    branch: String,
    profile_key: String,
}

/// A local persistent cache with atomic compare-and-swap. SQLite is confined to
/// the plugin crate; the Framework has no database dependency.
#[derive(Clone)]
pub struct SqliteSummaryStore {
    connection: Connection,
    admission: Arc<Semaphore>,
    options: SummaryStoreOptions,
}
impl SqliteSummaryStore {
    pub async fn open(
        path: impl AsRef<Path>,
        options: SummaryStoreOptions,
    ) -> Result<Self, ContextError> {
        options.validate()?;
        let connection = Connection::open(path).await.map_err(sql_error)?;
        Self::with_database(connection, options).await
    }
    pub async fn with_database(
        connection: Connection,
        options: SummaryStoreOptions,
    ) -> Result<Self, ContextError> {
        options.validate()?;

        connection
            .call(|connection| -> Result<(), ContextError> {
                connection
                    .busy_timeout(std::time::Duration::from_secs(5))
                    .map_err(sql_error)?;
                crate::schema::initialize(connection).map_err(|e| error(&e.to_string()))
            })
            .await
            .map_err(worker_error)?;
        Ok(Self {
            connection,
            admission: Arc::new(Semaphore::new(options.max_pending_operations)),
            options,
        })
    }
    pub async fn close(&self) -> Result<(), ContextError> {
        self.admission.close();
        Ok(())
    }
    async fn execute<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut tokio_rusqlite::rusqlite::Connection) -> Result<T, ContextError>
        + Send
        + 'static,
    ) -> Result<T, ContextError> {
        let permit = self
            .admission
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| error("summary store is closed"))?;
        self.connection
            .call(move |connection| {
                let _permit = permit;
                f(connection)
            })
            .await
            .map_err(worker_error)
    }
}
#[async_trait]
impl SummaryStore for SqliteSummaryStore {
    async fn load(&self, key: &SummaryKey) -> Result<Option<VersionedSummary>, ContextError> {
        let key = encode_key(key)?;
        let max = self.options.max_record_bytes;
        let loaded = self.execute(move |connection| {
            connection
                .query_row(
                    "SELECT version, length(CAST(summary_json AS BLOB)), summary_json FROM ef_context_summaries WHERE session_id=?1 AND branch=?2 AND profile_key=?3",
                    params![key.session_id, key.branch, key.profile_key],
                    |row| {
                        let length: usize = row.get(1)?;
                        if length > max {
                            return Err(tokio_rusqlite::rusqlite::Error::InvalidQuery);
                        }
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(2)?))
                    },
                )
                .optional()
                .map_err(sql_error)
        })
        .await?;
        loaded
            .map(|(version, data)| {
                let value: ConversationSummary =
                    serde_json::from_str(&data).map_err(|_| error("invalid persisted summary"))?;
                encode_value(&value, max)?;
                Ok(VersionedSummary { version, value })
            })
            .transpose()
    }
    async fn compare_exchange(
        &self,
        key: &SummaryKey,
        expected: Option<&str>,
        value: &ConversationSummary,
    ) -> Result<bool, ContextError> {
        let key = encode_key(key)?;
        let data = encode_value(value, self.options.max_record_bytes)?;
        let value = value.clone();
        let covered = i64::try_from(value.covered_messages)
            .map_err(|_| error("summary covered count overflow"))?;
        let expected = expected.map(str::to_owned);
        let max_records = self.options.max_records;
        self.execute(move |connection| {
            let tx = crate::database::begin(connection).map_err(sql_error)?;
            crate::lifecycle::ensure_session(&tx, &key.session_id)
                .map_err(|e| error(&e.to_string()))?;
            let current: Option<(String, String)> = tx
                .query_row(
                    "SELECT version, summary_json FROM ef_context_summaries WHERE session_id=?1 AND branch=?2 AND profile_key=?3",
                    params![key.session_id, key.branch, key.profile_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sql_error)?;
            // A newer source revision is never replaced by an older summary.
            if let Some((_, data)) = &current {
                let stored: ConversationSummary =
                    serde_json::from_str(data).map_err(|_| error("invalid persisted summary"))?;
                if stored.source_revision > value.source_revision {
                    return Ok(false);
                }
            }
            if current.as_ref().map(|(version, _)| version) != expected.as_ref() {
                return Ok(false);
            }
            if current.is_none() {
                let count: usize = tx
                    .query_row("SELECT count(*) FROM ef_context_summaries", [], |row| row.get(0))
                    .map_err(sql_error)?;
                if count >= max_records {
                    return Err(error("summary store record limit reached"));
                }
            }
            tx.execute(
                "INSERT INTO ef_context_summaries (session_id,branch,profile_key,version,covered_through_seq,summary_json,updated_at_ms) VALUES (?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(session_id,branch,profile_key) DO UPDATE SET version=excluded.version, covered_through_seq=excluded.covered_through_seq, summary_json=excluded.summary_json, updated_at_ms=excluded.updated_at_ms",
                params![
                    key.session_id,
                    key.branch,
                    key.profile_key,
                    uuid::Uuid::new_v4().to_string(),
                    covered,
                    data,
                    eliteforge_agent_core::unix_time_ms() as i64
                ],
            )
            .map_err(sql_error)?;
            tx.commit().map_err(sql_error)?;
            Ok(true)
        })
        .await
    }
    async fn delete(&self, key: &SummaryKey, expected: &str) -> Result<bool, ContextError> {
        let key = encode_key(key)?;
        let expected = expected.to_owned();
        self.execute(move |connection| {
            Ok(connection
                .execute(
                    "DELETE FROM ef_context_summaries WHERE session_id=?1 AND branch=?2 AND profile_key=?3 AND version=?4",
                    params![key.session_id, key.branch, key.profile_key, expected],
                )
                .map_err(sql_error)?
                == 1)
        })
        .await
    }
}

fn error(message: &str) -> ContextError {
    ContextError::Other(message.into())
}
fn sql_error(_: tokio_rusqlite::rusqlite::Error) -> ContextError {
    // SQL errors may contain paths or data. Keep exported error text bounded and private.
    error("summary database operation failed")
}
fn worker_error(failure: tokio_rusqlite::Error<ContextError>) -> ContextError {
    match failure {
        tokio_rusqlite::Error::Error(error) => error,
        _ => error("summary database worker unavailable"),
    }
}
fn encode_key(key: &SummaryKey) -> Result<Key, ContextError> {
    key.conversation.validate()?;
    if [&key.generation, &key.block_id, &key.policy_version]
        .iter()
        .any(|s| s.trim().is_empty() || s.len() > 1024 || s.contains(PROFILE_SEPARATOR))
    {
        return Err(error("invalid summary key"));
    }
    if key.configuration_digest.len() != 64
        || !key
            .configuration_digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit())
    {
        return Err(error("invalid summary configuration digest"));
    }
    Ok(Key {
        session_id: key.conversation.session_id.clone(),
        branch: key.conversation.branch.clone(),
        profile_key: [
            key.policy_version.as_str(),
            key.configuration_digest.as_str(),
            key.generation.as_str(),
            key.block_id.as_str(),
        ]
        .join(PROFILE_SEPARATOR),
    })
}
fn encode_value(value: &ConversationSummary, max: usize) -> Result<String, ContextError> {
    if value.format_version != 1
        || value.covered_messages == 0
        || value.covered_messages > value.source_revision
        || value.source_digest.len() != 64
        || !value.source_digest.bytes().all(|b| b.is_ascii_hexdigit())
        || value.summary.trim().is_empty()
    {
        return Err(error("invalid summary record"));
    }
    if value.summary.len() > max {
        return Err(error("summary record exceeds size limit"));
    }
    let encoded = serde_json::to_string(value).map_err(|_| error("invalid summary record"))?;
    if encoded.len() > max {
        return Err(error("summary record exceeds size limit"));
    }
    Ok(encoded)
}

#[async_trait]
impl crate::extensions::SqliteExtensionHost for SqliteSummaryStore {
    async fn prepare_extensions(
        &self,
        config: crate::extensions::ExtensionConfig,
    ) -> Result<crate::extensions::ExtensionReport, crate::extensions::ExtensionError> {
        self.execute(move |connection| Ok(config.prepare_connection(connection)))
            .await
            .map_err(|_| crate::extensions::ExtensionError::Worker)?
    }
}
