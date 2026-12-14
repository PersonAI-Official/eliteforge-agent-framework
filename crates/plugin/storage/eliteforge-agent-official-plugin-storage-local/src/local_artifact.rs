//! SQLite metadata plus filesystem payloads. The legacy agent_artifacts BLOB
//! table is deliberately ignored: its IDs have no local metadata rows.
use crate::SqliteDatabase as Connection;
use crate::{
    ArtifactChunk, ArtifactError, ArtifactId, ArtifactMetadata, ArtifactStore, FileArtifactStore,
};
use async_trait::async_trait;
use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use tokio_rusqlite::rusqlite::{self, OptionalExtension, params};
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
                c.execute_batch(
                    "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
                 CREATE TABLE IF NOT EXISTS ef_local_artifact_metadata (
                     id TEXT PRIMARY KEY, size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
                     created_at_unix_ms INTEGER NOT NULL
                 );",
                )
                .map_err(error)?;
                crate::lifecycle::initialize(c).map_err(error)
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
            let size_bytes: Option<u64> = c
                .query_row(
                    "SELECT size_bytes FROM ef_local_artifact_metadata WHERE id=?1",
                    [id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(error)?;
            Ok(ArtifactMetadata {
                id,
                size_bytes: size_bytes.ok_or(ArtifactError::NotFound)?,
            })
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
                    .prepare("SELECT id FROM ef_local_artifact_metadata")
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
}

// Tests sit beside the metadata logic; trait implementations follow below.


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
        let id = metadata.id.clone();
        let size_bytes = metadata.size_bytes;
        let recorded = self
            .work(move |c| {
                c.execute(
                    "INSERT INTO ef_local_artifact_metadata(id,size_bytes,created_at_unix_ms)
                 VALUES (?1,?2,CAST(unixepoch('subsec') * 1000 AS INTEGER))",
                    params![id.as_str(), size_bytes],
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
        let id = id.clone();
        let deleted_id = id.clone();
        self.work(move |c| {
            let tx = crate::database::begin(c).map_err(error)?;
            let referenced: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM ef_session_artifact_refs WHERE artifact_id=?1)",
                    [deleted_id.as_str()],
                    |r| r.get(0),
                )
                .map_err(error)?;
            if referenced {
                return Err(ArtifactError::Worker(
                    "artifact is referenced by a session".into(),
                ));
            }
            if tx
                .execute(
                    "DELETE FROM ef_local_artifact_metadata WHERE id=?1",
                    [deleted_id.as_str()],
                )
                .map_err(error)?
                == 0
            {
                return Err(ArtifactError::NotFound);
            }
            tx.execute(
                "INSERT OR IGNORE INTO ef_artifact_cleanup(artifact_id) VALUES (?1)",
                [deleted_id.as_str()],
            )
            .map_err(error)?;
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
