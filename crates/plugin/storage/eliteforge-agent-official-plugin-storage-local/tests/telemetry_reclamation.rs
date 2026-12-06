use eliteforge_agent_core::{TelemetryRetention, TelemetryStore};
use eliteforge_agent_official_plugin_storage_local::{SqliteDatabase, SqliteTelemetryStore};

fn retention() -> TelemetryRetention {
    TelemetryRetention {
        trace_max_age: std::time::Duration::from_secs(15 * 86400),
        metric_max_age: std::time::Duration::from_secs(5 * 86400),
        max_completed_traces: Some(50_000),
        max_bytes: None,
    }
}

async fn seed(database: &SqliteDatabase, timestamp: i64) {
    database.call(move |connection| -> rusqlite::Result<()> {
        connection.execute_batch("CREATE TABLE host_kept(value TEXT); INSERT INTO host_kept(rowid,value) VALUES(500,'durable');")?;
        let transaction = connection.transaction()?;
        let payload = serde_json::json!({"payload":"x".repeat(64 * 1024)}).to_string();
        for index in 0..128 {
            transaction.execute("INSERT INTO ef_telemetry_metric_points VALUES(?1,'large',?2,?3)", rusqlite::params![format!("point-{index}"), timestamp, payload])?;
        }
        transaction.commit()?;
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
    }).await.unwrap();
}

async fn pages(database: &SqliteDatabase) -> (u64, u64, u64) {
    database
        .call(|connection| -> rusqlite::Result<_> {
            Ok((
                connection.query_row("PRAGMA page_count", [], |row| row.get(0))?,
                connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?,
                connection.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?,
            ))
        })
        .await
        .unwrap()
}

async fn assert_host_row(database: &SqliteDatabase) {
    database
        .call(|connection| -> rusqlite::Result<()> {
            assert_eq!(
                connection.query_row("SELECT rowid,value FROM host_kept", [], |row| Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?
                )))?,
                (500, "durable".into())
            );
            assert_eq!(
                connection.query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))?,
                "ok"
            );
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn clear_releases_file_and_wal_pages_without_rewriting_host_rowids() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("telemetry.sqlite3");
    let database = SqliteDatabase::open(&path).await.unwrap();
    let store = SqliteTelemetryStore::with_database(database.clone(), retention())
        .await
        .unwrap();
    seed(&database, i64::MAX / 2).await;
    let before = std::fs::metadata(&path).unwrap().len();
    assert!(before > 8 * 1024 * 1024);
    assert_eq!(pages(&database).await.2, 2);
    store.clear().await.unwrap();
    let after = std::fs::metadata(&path).unwrap().len();
    // clear() reclaims only a bounded number of pages synchronously; the
    // remaining freelist is drained by later cleanup passes. What must hold
    // immediately: telemetry rows are gone, the file is smaller, the WAL is
    // truncated and the host tables survive untouched.
    assert!(after < before, "before={before}, after={after}");
    let after_pages = pages(&database).await;
    assert!(after_pages.1 > 0, "bounded clear leaves a freelist");
    assert_eq!(
        std::fs::metadata(path.with_extension("sqlite3-wal"))
            .unwrap()
            .len(),
        0
    );
    assert_host_row(&database).await;
    // Cleanup passes drain the remaining freelist to zero.
    store.cleanup().await.unwrap();
    store.cleanup().await.unwrap();
    assert_eq!(pages(&database).await.1, 0);
    database.close().await.unwrap();
    let reopened = SqliteDatabase::open(&path).await.unwrap();
    assert_eq!(pages(&reopened).await.2, 2);
    assert_host_row(&reopened).await;
    reopened.close().await.unwrap();
}

#[tokio::test]
async fn retention_reclaims_a_bounded_number_of_pages_per_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let database = SqliteDatabase::open(directory.path().join("retention.sqlite3"))
        .await
        .unwrap();
    let store = SqliteTelemetryStore::with_database(database.clone(), retention())
        .await
        .unwrap();
    seed(&database, 0).await;
    let before = pages(&database).await.0;
    store.cleanup().await.unwrap();
    let first = pages(&database).await;
    assert!(first.0 < before);
    assert!(before - first.0 <= 1030, "one cleanup must remain bounded");
    assert!(
        first.1 > 0,
        "remaining free pages are reclaimed on later passes"
    );
    for _ in 0..4 {
        store.cleanup().await.unwrap();
    }
    assert_eq!(pages(&database).await.1, 0);
    assert_host_row(&database).await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn opening_a_legacy_database_does_not_implicitly_rebuild_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("legacy.sqlite3");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE legacy(value TEXT); INSERT INTO legacy(rowid,value) VALUES(700,'kept');",
        )
        .unwrap();
    drop(connection);
    let database = SqliteDatabase::open(&path).await.unwrap();
    let store = SqliteTelemetryStore::with_database(database.clone(), retention())
        .await
        .unwrap();
    assert_eq!(pages(&database).await.2, 0);
    store.clear().await.unwrap();
    database
        .call(|connection| -> rusqlite::Result<()> {
            assert_eq!(
                connection.query_row("SELECT rowid FROM legacy", [], |row| row.get::<_, i64>(0))?,
                700
            );
            Ok(())
        })
        .await
        .unwrap();
    database.close().await.unwrap();
}

#[tokio::test]
async fn set_retention_enforces_max_bytes_and_reclaims_oldest_records() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("capped.sqlite3");
    let database = SqliteDatabase::open(&path).await.unwrap();
    let store = SqliteTelemetryStore::with_database(database.clone(), retention())
        .await
        .unwrap();
    seed(&database, i64::MAX / 2).await;
    let before = std::fs::metadata(&path).unwrap().len();
    assert!(before > 4 * 1024 * 1024);

    store
        .set_retention(TelemetryRetention {
            max_bytes: Some(1024 * 1024),
            ..retention()
        })
        .await
        .unwrap();
    // set_retention is non-blocking and notifies the background cleaner; drive bounded slices here.
    while store.cleanup_step().await.unwrap() {}

    let after = std::fs::metadata(&path).unwrap().len();
    assert!(after <= 1024 * 1024, "before={before}, after={after}");
    assert_eq!(pages(&database).await.1, 0);
    assert_host_row(&database).await;
    database.close().await.unwrap();
}

#[tokio::test]
async fn writes_shed_above_max_bytes_and_resume_after_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("shed.sqlite3");
    let cap = 1024 * 1024;
    let store = SqliteTelemetryStore::open(
        &path,
        TelemetryRetention {
            max_bytes: Some(cap),
            ..retention()
        },
    )
    .await
    .unwrap();
    seed(store.database(), i64::MAX / 2).await;
    assert!(std::fs::metadata(&path).unwrap().len() > cap);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // Next write observes disk >= max_bytes and sheds load immediately.
    store
        .write_metrics(vec![eliteforge_agent_core::TelemetryMetricPoint {
            point_id: "shed-point".into(),
            name: "shed.metric".into(),
            timestamp: i64::MAX / 2,
            ..Default::default()
        }])
        .await
        .unwrap();
    assert_eq!(
        store
            .metric_points(Some("shed.metric".into()).into(), 0, 10)
            .await
            .unwrap()
            .total,
        0
    );

    // Cleanup shrinks disk back under max_bytes, allowing new writes to resume.
    while store.cleanup_step().await.unwrap() {}
    let total_disk: u64 = ["", "-wal", "-shm"]
        .into_iter()
        .map(|s| {
            let mut os = path.as_os_str().to_os_string();
            os.push(s);
            std::fs::metadata(std::path::PathBuf::from(os))
                .map(|m| m.len())
                .unwrap_or(0)
        })
        .sum();
    assert!(total_disk <= cap, "total_disk={total_disk}, cap={cap}");

    store
        .write_metrics(vec![eliteforge_agent_core::TelemetryMetricPoint {
            point_id: "resumed-point".into(),
            name: "resumed.metric".into(),
            timestamp: i64::MAX / 2,
            ..Default::default()
        }])
        .await
        .unwrap();
    assert_eq!(
        store
            .metric_points(Some("resumed.metric".into()).into(), 0, 10)
            .await
            .unwrap()
            .total,
        1
    );
    store.database().clone().close().await.unwrap();
}
