//! Opening, the read pool, checkpoints and shutdown.

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use harness_store::writer::READ_POOL_SIZE;
use harness_store::{
    apply_migrations_with, meta, BlobStorageKind, Migration, Store, StoreConfig, StoreError, MIGRATIONS,
};
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

use crate::support::setup_base;

#[test]
fn read_pool_concurrency_empty_blob_and_shutdown() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    let (_dev, _ws, session_id) = setup_base(&store);

    // 0-byte blob must store inline cleanly
    let empty_ref = store.put_blob(b"", "application/octet-stream").expect("empty blob");
    let empty_meta = store.get_blob_meta(&empty_ref.blake3).expect("meta").expect("exists");
    assert_eq!(empty_meta.storage, BlobStorageKind::Inline);
    assert_eq!(store.get_blob(&empty_ref.blake3).expect("read empty"), Some(Vec::new()));

    // 4 concurrent readers sharing 2 read-only connections
    let barrier = Arc::new(Barrier::new(4));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        let sid = session_id.clone();
        readers.push(thread::spawn(move || {
            b.wait();
            for _ in 0..10 {
                let seq = s.get_stream_last_seq(sid.as_str()).expect("read seq").expect("exists");
                assert_eq!(seq, 1);
            }
        }));
    }
    for r in readers {
        r.join().expect("reader join");
    }

    store.flush().expect("flush");
    store.shutdown().expect("shutdown");

    let after_shutdown = store.put_blob(b"after", "text/plain");
    assert!(matches!(after_shutdown, Err(StoreError::ChannelClosed)));
}

#[test]
fn periodic_checkpoint_retries_when_reader_releases_during_idle() {
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
    let (_d, _w, sess) = setup_base(&store);
    let wal_path = tmp.path().join("database.sqlite-wal");

    // Pin the WAL before crossing the periodic threshold. No writes follow reader release.
    let reader = Connection::open(tmp.path().join("database.sqlite")).unwrap();
    reader.execute_batch("BEGIN; SELECT count(*) FROM event;").unwrap();
    let payload = json!({"message_id":"m-wal","kind":"text","text":"x".repeat(20_000)}).to_string();
    for i in 0..260 {
        let sid = sess.as_str().to_owned();
        let p = payload.clone();
        store
            .write_with(move |tx, _| {
                let seq: i64 = tx.query_row("SELECT last_seq + 1 FROM stream WHERE id=?1", [&sid], |r| r.get(0))?;
                tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (seq, &sid))?;
                tx.execute(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                     VALUES (?1,?2,?3,'message.part',1,?4,'run-wal',?5)",
                    (format!("ev-wal-{i}"), &sid, seq, 1000 + i as i64, &p),
                )?;
                Ok(())
            })
            .expect("append");
    }

    let wal_len = || std::fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert!(wal_len() >= 2 * 1024 * 1024, "pinned reader must prevent truncation");
    reader.execute_batch("ROLLBACK").unwrap();
    // The retry backs off, and a loaded machine adds to that. Waiting costs nothing when the cut comes early.
    let deadline = Instant::now() + Duration::from_secs(30);
    while wal_len() >= 512 * 1024 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(wal_len() < 512 * 1024, "idle truncation did not run: {} bytes", wal_len());
    store.shutdown().expect("shutdown");
}

#[test]
fn shutdown_drains_writes_and_reports_errors_and_panics() {
    // 1. Writers racing with a shutdown: every write that returned Ok is in the database.
    for _ in 0..2 {
        let tmp = TempDir::new().expect("tempdir");
        let mut cfg = StoreConfig::new(tmp.path());
        cfg.queue_capacity = 4;
        let store = Store::open(cfg).expect("open");

        let barrier = Arc::new(Barrier::new(5));
        let mut writer_handles = Vec::new();
        for tid in 0..4 {
            let s = store.clone();
            let b = Arc::clone(&barrier);
            writer_handles.push(thread::spawn(move || {
                b.wait();
                let mut committed = Vec::new();
                for i in 0..10 {
                    let key = format!("racing-write:{tid}:{i}");
                    let row = key.clone();
                    match s.write_with(move |tx, _| meta::set(tx, &row, &true)) {
                        Ok(()) => committed.push(key),
                        Err(StoreError::ChannelClosed) => break,
                        Err(other) => panic!("unexpected write error during shutdown race: {other}"),
                    }
                }
                committed
            }));
        }

        let s_shut = store.clone();
        let b_shut = Arc::clone(&barrier);
        let shut_handle = thread::spawn(move || {
            b_shut.wait();
            thread::sleep(Duration::from_millis(2));
            s_shut.shutdown().expect("shutdown must succeed");
        });

        let mut expected_keys = Vec::new();
        for h in writer_handles {
            expected_keys.extend(h.join().expect("writer join"));
        }
        shut_handle.join().expect("shutdown join");

        let raw = Connection::open(tmp.path().join("database.sqlite")).expect("raw");
        let stored: Vec<String> = raw
            .prepare("SELECT key FROM meta WHERE key LIKE 'racing-write:%' ORDER BY key")
            .and_then(|mut rows| rows.query_map([], |r| r.get(0))?.collect())
            .expect("stored keys");
        expected_keys.sort();
        assert_eq!(stored, expected_keys);
    }

    // 2. A reader that keeps the log from being cut does not fail the shutdown: a hot deployment hands the database
    // over with this call. The next process finds every commit, also while the reader is still there.
    {
        let tmp = TempDir::new().expect("tempdir busy");
        let store = Store::open(StoreConfig::new(tmp.path())).expect("open");

        let ext = Connection::open(tmp.path().join("database.sqlite")).expect("ext open");
        ext.execute_batch("BEGIN; SELECT COUNT(*) FROM stream;").expect("hold read snapshot");

        // Perform a write so WAL has frames that cannot be truncated while ext holds snapshot.
        store
            .write_with(|tx, _| Ok(tx.execute("INSERT INTO meta(key, value_json) VALUES('handed-over', '1')", [])?))
            .expect("write");

        store.shutdown().expect("a reader does not fail the shutdown");
        drop(store);
        let next = Store::open(StoreConfig::new(tmp.path())).expect("the next process opens the database");
        let found: i64 = next
            .read_with(|conn| {
                Ok(conn.query_row("SELECT COUNT(*) FROM meta WHERE key = 'handed-over'", [], |r| r.get(0))?)
            })
            .expect("read");
        assert_eq!(found, 1);
        next.write_with(|_, _| Ok(())).expect("the next process can write");
    }

    // 3. A recovered worker panic must not poison the final checkpoint.
    {
        let tmp = TempDir::new().expect("tempdir panic");
        let store = Store::open(StoreConfig::new(tmp.path())).expect("open");
        let write_err = store
            .write_with(|_, _| -> Result<(), StoreError> { panic!("boom in writer") })
            .expect_err("panicking write_with returns ChannelClosed");
        assert!(matches!(write_err, StoreError::ChannelClosed));

        store.write_with(|_, _| Ok(())).expect("replacement writer accepts work");
        store.shutdown().expect("successful recovery permits handoff");
    }
}

#[test]
fn a_panicking_reader_keeps_its_connection_and_a_newer_database_is_refused() {
    // 1. ReadPool recovers from closure panics without leaking connections.
    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    for _ in 0..store.read_pool_size() {
        let s = store.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _ = s.read_with(|_| -> Result<(), StoreError> {
                panic!("simulated reader panic");
            });
        }));
        assert!(res.is_err());
    }
    let val = store
        .read_with(|conn| conn.query_row("SELECT 42", [], |r| r.get::<_, i64>(0)).map_err(StoreError::from))
        .expect("read pool must still serve after panics");
    assert_eq!(val, 42);

    // 2. BEGIN IMMEDIATE prevents SQLITE_BUSY_SNAPSHOT when external writer holds a transaction.
    let db_path = tmp.path().join("database.sqlite");
    let b1 = Arc::new(Barrier::new(2));
    let b1_ext = Arc::clone(&b1);
    let ext_handle = thread::spawn(move || {
        let ext = Connection::open(&db_path).expect("open ext");
        ext.execute_batch("PRAGMA busy_timeout = 5000;").expect("busy timeout");
        ext.execute_batch("BEGIN IMMEDIATE;").expect("ext begin immediate");
        ext.execute(
            "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
             VALUES ('ws-ext', 'D:/ext', 'd:/ext', 1)",
            [],
        )
        .expect("ext insert");
        b1_ext.wait();
        thread::sleep(Duration::from_millis(120));
        ext.execute_batch("COMMIT;").expect("ext commit");
    });

    b1.wait();
    store
        .write_with(|tx, _| {
            let _cnt: i64 = tx.query_row("SELECT COUNT(*) FROM workspace", [], |r| r.get(0))?;
            thread::sleep(Duration::from_millis(150));
            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES ('ws-int', 'D:/int', 'd:/int', 2)",
                [],
            )?;
            Ok(())
        })
        .expect("BEGIN IMMEDIATE writer tx must wait cleanly without SQLITE_BUSY_SNAPSHOT");
    ext_handle.join().expect("ext join");

    // 3. apply_migrations_with rejects opening a database with unknown higher migration version.
    let tmp2 = TempDir::new().expect("tempdir 2");
    let mut conn = Connection::open(tmp2.path().join("mig.sqlite")).expect("open");
    let v1 = MIGRATIONS[0];
    let v2 = Migration { version: 2, sql: "CREATE TABLE future_table (id TEXT PRIMARY KEY);" };
    apply_migrations_with(&mut conn, &[v1, v2]).expect("apply v1+v2");
    let downgrade_err =
        apply_migrations_with(&mut conn, &[v1]).expect_err("opening DB with unknown newer migration version must fail");
    assert!(matches!(downgrade_err, StoreError::UnsupportedMigrationVersion { version: 2 }));
}

#[test]
fn connections_and_offline_snapshots_get_their_pragmas() {
    assert_eq!(READ_POOL_SIZE, 8);

    let tmp = TempDir::new().expect("tempdir");
    let store = Store::open(StoreConfig::new(tmp.path())).expect("open store");
    assert_eq!(store.read_pool_size(), 8);

    // Writer pragmas
    let (w_journal, w_sync, w_cache, w_temp, w_mmap): (String, i64, i64, i64, i64) = store
        .write_with(|tx, _| {
            Ok((
                tx.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA synchronous;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA cache_size;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA temp_store;", [], |r| r.get(0))?,
                tx.query_row("PRAGMA mmap_size;", [], |r| r.get(0))?,
            ))
        })
        .expect("query writer pragmas");
    assert_eq!(w_journal.to_lowercase(), "wal");
    assert_eq!(w_sync, 1, "WAL mode must use synchronous = NORMAL (1)");
    assert_eq!(w_cache, -64000);
    assert_eq!(w_temp, 2, "temp_store must be MEMORY (2)");
    assert!(w_mmap >= 0);

    // Verify all 8 ReadPool connections can be borrowed concurrently and have the tuned pragmas.
    let barrier = Arc::new(Barrier::new(READ_POOL_SIZE));
    let mut handles = Vec::with_capacity(READ_POOL_SIZE);
    for _ in 0..READ_POOL_SIZE {
        let s = store.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            s.read_with(|conn| {
                b.wait();
                let qo: i64 = conn.query_row("PRAGMA query_only;", [], |r| r.get(0))?;
                let cache: i64 = conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let temp: i64 = conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))?;
                let mmap: i64 = conn.query_row("PRAGMA mmap_size;", [], |r| r.get(0))?;
                Ok((qo, cache, temp, mmap))
            })
            .expect("read pool pragmas")
        }));
    }
    for h in handles {
        let (qo, cache, temp, mmap) = h.join().expect("join reader");
        assert_eq!(qo, 1);
        assert_eq!(cache, -64000);
        assert_eq!(temp, 2);
        assert!(mmap >= 0);
    }

    store.shutdown().expect("shutdown cleanly");

    // Offline immutable snapshot must also open cleanly with read-only pragmas.
    let offline = Store::open_offline_snapshot(&tmp.path().join("database.sqlite")).expect("open offline snapshot");
    let (o_cache, o_temp): (i64, i64) = offline
        .read_with(|conn| {
            Ok((
                conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?,
                conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))?,
            ))
        })
        .expect("offline pragmas");
    assert_eq!(o_cache, -64000);
    assert_eq!(o_temp, 2);
}
