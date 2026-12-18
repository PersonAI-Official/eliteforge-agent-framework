//! SQLite metadata plus filesystem payloads: `ef_artifacts` rows are the
//! reference counts of `ef_session_artifacts` and the durable cleanup queue.
use crate::SqliteDatabase as Connection;
use crate::{
    ArtifactChunk, ArtifactError, ArtifactId, ArtifactMetadata, ArtifactStore, FileArtifactStore,
    SessionAutoArtifactQuota,
};
use async_trait::async_trait;
use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tokio_rusqlite::rusqlite::{self, OptionalExtension, params, params_from_iter};
use tokio_util::sync::CancellationToken;

const ORPHAN_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone)]
pub struct LocalArtifactStore {
    connection: Connection,
    admission: Arc<Semaphore>,
    files: FileArtifactStore,
}

fn error(_: impl std::fmt::Display) -> ArtifactError {
    ArtifactError::Worker("local artifact metadata operation failed".into())
}

impl LocalArtifactStore {
    pub async fn open(
        path: impl AsRef<Path>,
        files: FileArtifactStore,
    ) -> Result<Self, ArtifactError> {
        let connection = Connection::open(path).await.map_err(error)?;
        Self::with_database(connection, files).await
    }
    pub async fn with_database(
        connection: Connection,
        files: FileArtifactStore,
    ) -> Result<Self, ArtifactError> {
        connection
            .call(|c| -> Result<(), ArtifactError> {
                c.busy_timeout(Duration::from_secs(5)).map_err(error)?;
                crate::schema::initialize(c).map_err(error)
            })
            .await
            .map_err(error)?;
        let store = Self {
            connection,
            admission: Arc::new(Semaphore::new(64)),
            files,
        };
        store.collect_orphans().await?;
        Ok(store)
    }

    pub async fn close(&self) -> Result<(), ArtifactError> {
        self.admission.close();
        Ok(())
    }

    async fn work<T: Send + 'static>(
        &self,
        task: impl FnOnce(&mut rusqlite::Connection) -> Result<T, ArtifactError> + Send + 'static,
    ) -> Result<T, ArtifactError> {
        let permit = self
            .admission
            .clone()
            .acquire_owned()
            .await
            .map_err(error)?;
        self.connection
            .call(move |c| {
                let _permit = permit;
                task(c)
            })
            .await
            .map_err(|failure| match failure {
                tokio_rusqlite::Error::Error(error) => error,
                _ => error("worker"),
            })
    }

    async fn metadata(&self, id: &ArtifactId) -> Result<ArtifactMetadata, ArtifactError> {
        let id = id.clone();
        self.work(move |c| {
            let size_bytes: Option<i64> = c
                .query_row(
                    "SELECT size_bytes FROM ef_artifacts WHERE id=?1 AND pending_delete=0",
                    [id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(error)?;
            let size_bytes = u64::try_from(size_bytes.ok_or(ArtifactError::NotFound)?)
                .map_err(|_| error("invalid stored artifact size"))?;
            Ok(ArtifactMetadata { id, size_bytes })
        })
        .await
    }

    /// Sweep only files older than one day, leaving current in-flight writes
    /// and another process's publication window intact.
    pub async fn collect_orphans(&self) -> Result<usize, ArtifactError> {
        self.collect_orphans_older_than(ORPHAN_GRACE).await
    }

    async fn collect_orphans_older_than(
        &self,
        minimum_age: Duration,
    ) -> Result<usize, ArtifactError> {
        let referenced = self
            .work(|c| {
                let mut stmt = c
                    .prepare("SELECT id FROM ef_artifacts WHERE pending_delete=0")
                    .map_err(error)?;
                let rows = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .map_err(error)?;
                rows.collect::<rusqlite::Result<HashSet<String>>>()
                    .map_err(error)
            })
            .await?;
        self.files.collect_orphans(referenced, minimum_age).await
    }

    async fn session_exists(&self, session: &str) -> Result<bool, ArtifactError> {
        let session = session.to_owned();
        self.work(move |c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM ef_sessions WHERE id=?1 AND deleted_at_ms IS NULL)",
                [&session],
                |row| row.get(0),
            )
            .map_err(error)
        })
        .await
    }

    /// Record a published file as an explicit (unowned, non-quota) artifact.
    async fn record_artifact(
        &self,
        metadata: ArtifactMetadata,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let id = metadata.id.clone();
        let size_bytes = metadata.size_bytes;
        let recorded = self
            .work(move |c| {
                c.execute(
                    "INSERT INTO ef_artifacts(id,size_bytes,owned,pending_delete,created_at_ms) VALUES (?1,?2,0,0,?3)",
                    params![id.as_str(), size_bytes, eliteforge_agent_core::unix_time_ms() as i64],
                )
                .map_err(error)?;
                Ok(())
            })
            .await;
        if recorded.is_err() {
            // Best effort rollback. A crash here leaves an aged orphan for GC.
            let _ = self
                .files
                .remove(&metadata.id, CancellationToken::new())
                .await;
        }
        recorded.map(|()| metadata)
    }

    /// Record `metadata` as a session-owned automatic artifact and enforce the
    /// per-session FIFO quota in one transaction. The owning session must be a
    /// live (non-deleted) `ef_sessions` row, checked inside the same
    /// transaction like `attach_artifact`. On any failure the transaction rolls
    /// back and the just-published file is removed, leaving no orphan.
    async fn record_auto_overflow(
        &self,
        metadata: ArtifactMetadata,
        session: &str,
        quota: SessionAutoArtifactQuota,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let id = metadata.id.clone();
        let size_bytes = metadata.size_bytes;
        let session = session.to_owned();
        let max_files = i64::try_from(quota.max_files).unwrap_or(i64::MAX);
        let max_total = i64::try_from(quota.max_total_bytes).unwrap_or(i64::MAX);
        let recorded = self
            .work(move |c| {
                let tx = crate::database::begin(c).map_err(error)?;
                let session_alive: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM ef_sessions WHERE id=?1 AND deleted_at_ms IS NULL)",
                        [&session],
                        |row| row.get(0),
                    )
                    .map_err(error)?;
                if !session_alive {
                    return Err(ArtifactError::NotFound);
                }
                let ordinal: i64 = tx
                    .query_row(
                        "SELECT COALESCE(MAX(ordinal),0)+1 FROM ef_session_auto_artifacts WHERE session_id=?1",
                        [&session],
                        |row| row.get(0),
                    )
                    .map_err(error)?;
                let now = eliteforge_agent_core::unix_time_ms() as i64;
                tx.execute(
                    "INSERT INTO ef_artifacts(id,size_bytes,owned,pending_delete,created_at_ms) VALUES (?1,?2,1,0,?3)",
                    params![id.as_str(), size_bytes, now],
                )
                .map_err(error)?;
                tx.execute(
                    "INSERT INTO ef_session_artifacts(session_id,artifact_id) VALUES (?1,?2) ON CONFLICT(session_id,artifact_id) DO NOTHING",
                    params![session, id.as_str()],
                )
                .map_err(error)?;
                tx.execute(
                    "INSERT INTO ef_session_auto_artifacts(session_id,artifact_id,ordinal,size_bytes,created_at_ms) VALUES (?1,?2,?3,?4,?5)",
                    params![session, id.as_str(), ordinal, size_bytes, now],
                )
                .map_err(error)?;
                let (count, total): (i64, i64) = tx
                    .query_row(
                        "SELECT COUNT(*),COALESCE(SUM(size_bytes),0) FROM ef_session_auto_artifacts WHERE session_id=?1",
                        [&session],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(error)?;
                let mut evicted: Vec<String> = Vec::new();
                if count > max_files || total > max_total {
                    let mut remaining_count = count;
                    let mut remaining_total = total;
                    let mut statement = tx
                        .prepare(
                            "SELECT artifact_id,size_bytes FROM ef_session_auto_artifacts WHERE session_id=?1 ORDER BY ordinal ASC",
                        )
                        .map_err(error)?;
                    let rows = statement
                        .query_map([&session], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                        })
                        .map_err(error)?;
                    for row in rows {
                        if remaining_count <= max_files && remaining_total <= max_total {
                            break;
                        }
                        let (artifact, size) = row.map_err(error)?;
                        if artifact == id.as_str() {
                            continue;
                        }
                        evicted.push(artifact);
                        remaining_count -= 1;
                        remaining_total -= size;
                    }
                    if remaining_count > max_files || remaining_total > max_total {
                        return Err(ArtifactError::InvalidLimits(
                            "auto artifact quota cannot hold the new artifact",
                        ));
                    }
                }
                for artifact in &evicted {
                    tx.execute(
                        "DELETE FROM ef_session_auto_artifacts WHERE session_id=?1 AND artifact_id=?2",
                        params![session, artifact],
                    )
                    .map_err(error)?;
                    tx.execute(
                        "DELETE FROM ef_session_artifacts WHERE session_id=?1 AND artifact_id=?2",
                        params![session, artifact],
                    )
                    .map_err(error)?;
                }
                if !evicted.is_empty() {
                    // Evicted automatic artifacts leave the cleanup queue only
                    // when no other session still references them.
                    tx.execute(
                        &format!(
                            "UPDATE ef_artifacts SET owned=0,pending_delete=1 WHERE pending_delete=0 AND id IN ({}) AND NOT EXISTS(SELECT 1 FROM ef_session_artifacts WHERE artifact_id=ef_artifacts.id)",
                            crate::schema::placeholders(evicted.len())
                        ),
                        params_from_iter(evicted.iter().cloned()),
                    )
                    .map_err(error)?;
                }
                tx.commit().map_err(error)?;
                Ok(evicted)
            })
            .await;
        let evicted = match recorded {
            Ok(evicted) => evicted,
            Err(failure) => {
                // Rows rolled back (or never started); remove the published
                // file so a missing/deleted session leaves nothing behind.
                let _ = self
                    .files
                    .remove(&metadata.id, CancellationToken::new())
                    .await;
                return Err(failure);
            }
        };
        if !evicted.is_empty() {
            let database = self.connection.clone();
            let files = self.files.clone();
            if database.in_transaction() {
                self.connection.after_commit(async move {
                    crate::lifecycle::cleanup_artifacts(&database, &files).await;
                });
            } else {
                crate::lifecycle::cleanup_artifacts(&database, &files).await;
            }
        }
        Ok(metadata)
    }
}

fn validate_auto_overflow(
    session: &str,
    quota: SessionAutoArtifactQuota,
) -> Result<(), ArtifactError> {
    if session.trim().is_empty() {
        return Err(ArtifactError::InvalidLimits(
            "auto artifact session cannot be blank",
        ));
    }
    if quota.max_total_bytes == 0 || quota.max_files == 0 {
        return Err(ArtifactError::InvalidLimits(
            "auto artifact quota must be positive",
        ));
    }
    Ok(())
}

#[async_trait]
impl ArtifactStore for LocalArtifactStore {
    fn max_artifact_bytes(&self) -> usize {
        self.files.max_artifact_bytes()
    }
    fn max_read_bytes(&self) -> usize {
        self.files.max_read_bytes()
    }

    async fn put(
        &self,
        bytes: Vec<u8>,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let metadata = self.files.put(bytes, cancellation).await?;
        self.record_artifact(metadata).await
    }

    async fn put_file_path(
        &self,
        path: &Path,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let metadata = self.files.put_path(path, cancellation).await?;
        self.record_artifact(metadata).await
    }

    /// Publish an automatic overflow artifact and attach it to `session` in one
    /// transaction. Per-session ordinals are allocated inside that transaction
    /// and the oldest automatic artifacts are evicted FIFO until both quota
    /// limits hold. The session must be a live (non-deleted) row; otherwise
    /// `NotFound` is returned and no artifact row or file remains.
    async fn put_auto_overflow(
        &self,
        bytes: Vec<u8>,
        session: &str,
        quota: SessionAutoArtifactQuota,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        validate_auto_overflow(session, quota)?;
        if bytes.len() as u64 > quota.max_total_bytes
            || bytes.len() > self.files.max_artifact_bytes()
        {
            return Err(ArtifactError::TooLarge);
        }
        // Validate before writing so the common missing/deleted-session case
        // creates no file at all; the metadata transaction re-checks atomically.
        if !self.session_exists(session).await? {
            return Err(ArtifactError::NotFound);
        }
        let metadata = self.files.put(bytes, cancellation).await?;
        self.record_auto_overflow(metadata, session, quota).await
    }

    /// Streaming variant of [`ArtifactStore::put_auto_overflow`]: bytes are
    /// copied from `path` in bounded chunks, then validated/attached/quotaed
    /// in the same metadata transaction as the byte API.
    async fn put_auto_overflow_file(
        &self,
        path: &Path,
        session: &str,
        quota: SessionAutoArtifactQuota,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        validate_auto_overflow(session, quota)?;
        let length = std::fs::metadata(path)?.len();
        if length > quota.max_total_bytes || length > self.files.max_artifact_bytes() as u64 {
            return Err(ArtifactError::TooLarge);
        }
        if !self.session_exists(session).await? {
            return Err(ArtifactError::NotFound);
        }
        let metadata = self.files.put_path(path, cancellation).await?;
        self.record_auto_overflow(metadata, session, quota).await
    }

    async fn read(
        &self,
        id: &ArtifactId,
        offset: u64,
        length: usize,
        cancellation: CancellationToken,
    ) -> Result<ArtifactChunk, ArtifactError> {
        let metadata = self.metadata(id).await?;
        let chunk = self.files.read(id, offset, length, cancellation).await?;
        if chunk.metadata.size_bytes != metadata.size_bytes {
            return Err(ArtifactError::Worker(
                "artifact metadata/file size mismatch".into(),
            ));
        }
        Ok(chunk)
    }

    async fn remove(
        &self,
        id: &ArtifactId,
        cancellation: CancellationToken,
    ) -> Result<(), ArtifactError> {
        if cancellation.is_cancelled() {
            return Err(ArtifactError::Cancelled);
        }
        let deleted_id = id.clone();
        self.work(move |c| {
            let tx = crate::database::begin(c).map_err(error)?;
            let referenced: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_session_artifacts WHERE artifact_id=?1)",
                    [deleted_id.as_str()],
                    |r| r.get(0),
                )
                .map_err(error)?;
            if referenced {
                return Err(ArtifactError::Worker(
                    "artifact is referenced by a session".into(),
                ));
            }
            // The row stays as the durable cleanup queue entry until the file is gone.
            if tx
                .execute(
                    "UPDATE ef_artifacts SET owned=0,pending_delete=1 WHERE id=?1 AND pending_delete=0",
                    [deleted_id.as_str()],
                )
                .map_err(error)?
                == 0
            {
                return Err(ArtifactError::NotFound);
            }
            tx.commit().map_err(error)
        })
        .await?;
        let database = self.connection.clone();
        let files = self.files.clone();
        if database.in_transaction() {
            self.connection.after_commit(async move {
                crate::lifecycle::cleanup_artifacts(&database, &files).await;
            });
        } else {
            crate::lifecycle::cleanup_artifacts(&database, &files).await;
        }
        Ok(())
    }
}

#[async_trait]
impl crate::extensions::SqliteExtensionHost for LocalArtifactStore {
    async fn prepare_extensions(
        &self,
        config: crate::extensions::ExtensionConfig,
    ) -> Result<crate::extensions::ExtensionReport, crate::extensions::ExtensionError> {
        self.work(move |connection| Ok(config.prepare_connection(connection)))
            .await
            .map_err(|_| crate::extensions::ExtensionError::Worker)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileArtifactLimits, SqliteLifecycleStore};
    use eliteforge_agent_core::{SessionLifecycleStore, SessionRecord};

    struct Fixture {
        _directory: tempfile::TempDir,
        database: Connection,
        lifecycle: SqliteLifecycleStore,
        store: LocalArtifactStore,
    }

    async fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let artifacts = directory.path().join("artifacts");
        std::fs::create_dir(&artifacts).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&artifacts, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let database = Connection::open(directory.path().join("state.db"))
            .await
            .unwrap();
        let lifecycle = SqliteLifecycleStore::with_database(database.clone())
            .await
            .unwrap();
        let files = FileArtifactStore::open(&artifacts, FileArtifactLimits::default()).unwrap();
        let store = LocalArtifactStore::with_database(database.clone(), files)
            .await
            .unwrap();
        Fixture {
            _directory: directory,
            database,
            lifecycle,
            store,
        }
    }

    impl Fixture {
        async fn session(&self, id: &str) {
            let mut record = SessionRecord::new(id);
            record.id = id.to_owned();
            self.lifecycle.create_session(record).await.unwrap();
        }

        async fn artifact_rows(&self) -> i64 {
            self.database
                .call(|c| {
                    c.query_row("SELECT COUNT(*) FROM ef_artifacts", [], |row| row.get(0))
                        .map_err(|error| error.to_string())
                })
                .await
                .unwrap()
        }
    }

    async fn collect(store: &LocalArtifactStore, id: &ArtifactId) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut offset = 0u64;
        loop {
            let chunk = store
                .read(id, offset, 8192, CancellationToken::new())
                .await
                .unwrap();
            bytes.extend_from_slice(&chunk.bytes);
            if chunk.eof() {
                break;
            }
            offset = chunk.next_offset();
        }
        bytes
    }

    #[tokio::test]
    async fn put_path_streams_bytes_and_validates_sessions() {
        let fixture = fixture().await;
        fixture.session("session-a").await;

        let source = fixture._directory.path().join("source.bin");
        let source_bytes: Vec<u8> = (0..150 * 1024).map(|i| ((i * 31) % 251) as u8).collect();
        std::fs::write(&source, &source_bytes).unwrap();

        // Explicit path publish streams the exact source and stays unowned.
        let metadata = fixture
            .store
            .put_file_path(&source, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(metadata.size_bytes, source_bytes.len() as u64);
        assert_eq!(collect(&fixture.store, &metadata.id).await, source_bytes);
        assert!(
            !fixture
                .lifecycle
                .has_artifact("session-a", metadata.id.as_str())
                .await
                .unwrap()
        );

        // Auto overflow path publish streams, attaches and counts against quota.
        let auto = fixture
            .store
            .put_auto_overflow_file(
                &source,
                "session-a",
                SessionAutoArtifactQuota::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(auto.size_bytes, source_bytes.len() as u64);
        assert_eq!(collect(&fixture.store, &auto.id).await, source_bytes);
        assert!(
            fixture
                .lifecycle
                .has_artifact("session-a", auto.id.as_str())
                .await
                .unwrap()
        );

        // Missing/deleted sessions are rejected without leaving rows or files.
        let rows_before = fixture.artifact_rows().await;
        let files_before = std::fs::read_dir(fixture._directory.path().join("artifacts"))
            .unwrap()
            .count();
        let missing = fixture
            .store
            .put_auto_overflow_file(
                &source,
                "missing-session",
                SessionAutoArtifactQuota::default(),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(missing, Err(ArtifactError::NotFound)));
        let missing_bytes = fixture
            .store
            .put_auto_overflow(
                vec![1u8; 16],
                "missing-session",
                SessionAutoArtifactQuota::default(),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(missing_bytes, Err(ArtifactError::NotFound)));
        assert_eq!(fixture.artifact_rows().await, rows_before);
        assert_eq!(
            std::fs::read_dir(fixture._directory.path().join("artifacts"))
                .unwrap()
                .count(),
            files_before
        );

        // Quota/limit failures also happen before anything is published.
        let too_large = fixture
            .store
            .put_auto_overflow_file(
                &source,
                "session-a",
                SessionAutoArtifactQuota::new(1000, 8),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(too_large, Err(ArtifactError::TooLarge)));
        let invalid = fixture
            .store
            .put_auto_overflow(
                vec![1u8; 8],
                "session-a",
                SessionAutoArtifactQuota::new(0, 8),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(invalid, Err(ArtifactError::InvalidLimits(_))));
        assert_eq!(fixture.artifact_rows().await, rows_before);
        assert_eq!(
            std::fs::read_dir(fixture._directory.path().join("artifacts"))
                .unwrap()
                .count(),
            files_before
        );
    }

    #[tokio::test]
    async fn text_quota_eviction_never_evicts_plain_media_artifacts() {
        let fixture = fixture().await;
        fixture.session("session-media").await;
        let quota = SessionAutoArtifactQuota::new(1000, 2);
        let token = CancellationToken::new;

        let first = fixture
            .store
            .put_auto_overflow(vec![1u8; 400], "session-media", quota, token())
            .await
            .unwrap();
        let second = fixture
            .store
            .put_auto_overflow(vec![2u8; 400], "session-media", quota, token())
            .await
            .unwrap();
        // Inline media goes through plain put + attach_artifact (never quota).
        let media = fixture.store.put(vec![3u8; 400], token()).await.unwrap();
        fixture
            .lifecycle
            .attach_artifact("session-media", media.id.as_str(), true)
            .await
            .unwrap();
        // The third auto artifact evicts the oldest TEXT artifact only.
        let third = fixture
            .store
            .put_auto_overflow(vec![4u8; 400], "session-media", quota, token())
            .await
            .unwrap();
        assert!(
            !fixture
                .lifecycle
                .has_artifact("session-media", first.id.as_str())
                .await
                .unwrap()
        );
        assert!(
            fixture
                .lifecycle
                .has_artifact("session-media", second.id.as_str())
                .await
                .unwrap()
        );
        assert!(
            fixture
                .lifecycle
                .has_artifact("session-media", third.id.as_str())
                .await
                .unwrap()
        );
        assert!(
            fixture
                .lifecycle
                .has_artifact("session-media", media.id.as_str())
                .await
                .unwrap()
        );
        assert_eq!(collect(&fixture.store, &media.id).await, vec![3u8; 400]);
        let auto_rows: i64 = fixture
            .database
            .call(|c| {
                c.query_row(
                    "SELECT COUNT(*) FROM ef_session_auto_artifacts WHERE session_id='session-media'",
                    [],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())
            })
            .await
            .unwrap();
        assert_eq!(auto_rows, 2);
    }

    #[tokio::test]
    async fn has_artifact_is_scoped_to_session() {
        let fixture = fixture().await;
        fixture.session("session-a").await;
        fixture.session("session-b").await;
        let artifact = fixture
            .store
            .put_auto_overflow(
                vec![5u8; 128],
                "session-a",
                SessionAutoArtifactQuota::default(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            fixture
                .lifecycle
                .has_artifact("session-a", artifact.id.as_str())
                .await
                .unwrap(),
            "owning session sees the auto artifact"
        );
        assert!(
            !fixture
                .lifecycle
                .has_artifact("session-b", artifact.id.as_str())
                .await
                .unwrap(),
            "another session does not own the auto artifact"
        );
        // An explicitly attached plain artifact is likewise scoped to the
        // session it was attached to.
        let explicit = fixture
            .store
            .put(vec![6u8; 64], CancellationToken::new())
            .await
            .unwrap();
        fixture
            .lifecycle
            .attach_artifact("session-b", explicit.id.as_str(), true)
            .await
            .unwrap();
        assert!(
            fixture
                .lifecycle
                .has_artifact("session-b", explicit.id.as_str())
                .await
                .unwrap(),
            "explicitly attached artifact is visible to its session"
        );
        assert!(
            !fixture
                .lifecycle
                .has_artifact("session-a", explicit.id.as_str())
                .await
                .unwrap(),
            "explicitly attached artifact is not visible to another session"
        );
    }
}
