use harness_store::{apply_migrations_with, sql_checksum, Migration, Store, StoreConfig, StoreError, MIGRATIONS};
use rusqlite::Connection;
use tempfile::TempDir;

#[test]
fn crlf_checkout_has_same_checksum_as_lf() {
    for m in MIGRATIONS {
        let lf = m.sql.replace("\r\n", "\n");
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(sql_checksum(&lf), sql_checksum(&crlf), "version {}", m.version);
        // Databases hold the hash of the raw bytes from before line endings were ignored.
        assert_eq!(sql_checksum(&lf), blake3::hash(lf.as_bytes()).to_hex().to_string());
    }
}

#[test]
fn migration_idempotent_and_checksum_tamper_rejected() {
    let tmp = TempDir::new().expect("tempdir");
    let root = tmp.path().to_path_buf();

    {
        let store = Store::open(StoreConfig::new(&root)).expect("first open");
        assert!(root.join("database.sqlite").exists());
        assert!(root.join("blobs").is_dir());
        assert!(root.join("exports").is_dir());
        assert_eq!(store.read_pool_size(), 8);

        let (checksum, mode, fk, r_cache, r_temp): (String, String, i64, i64, i64) = store
            .read_with(|conn| {
                let c: String =
                    conn.query_row("SELECT checksum FROM schema_migration WHERE version = 1", [], |r| r.get(0))?;
                let m: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
                let f: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
                let cache: i64 = conn.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let temp: i64 = conn.query_row("PRAGMA temp_store;", [], |r| r.get(0))?;
                Ok((c, m, f, cache, temp))
            })
            .expect("read pragmas");
        let (w_mode, w_fk, w_sync, w_cache, w_temp): (String, i64, i64, i64, i64) = store
            .write_with(|tx, _| {
                let m: String = tx.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
                let f: i64 = tx.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
                let s: i64 = tx.query_row("PRAGMA synchronous;", [], |r| r.get(0))?;
                let cache: i64 = tx.query_row("PRAGMA cache_size;", [], |r| r.get(0))?;
                let temp: i64 = tx.query_row("PRAGMA temp_store;", [], |r| r.get(0))?;
                Ok((m, f, s, cache, temp))
            })
            .expect("writer pragmas");
        assert_eq!(checksum, sql_checksum(MIGRATIONS[0].sql));
        assert_eq!(mode.to_lowercase(), "wal");
        assert_eq!(fk, 1);
        assert_eq!(r_cache, -64000);
        assert_eq!(r_temp, 2); // MEMORY = 2
        assert_eq!(w_mode.to_lowercase(), "wal");
        assert_eq!(w_fk, 1);
        assert_eq!(w_sync, 1); // NORMAL = 1
        assert_eq!(w_cache, -64000);
        assert_eq!(w_temp, 2); // MEMORY = 2
        store.shutdown().expect("shutdown");
    }

    // Reopen must be idempotent.
    {
        let store = Store::open(StoreConfig::new(&root)).expect("second open idempotent");
        store.flush().expect("flush");
        store.shutdown().expect("shutdown");
    }

    // Tamper stored checksum in schema_migration.
    {
        let conn = Connection::open(root.join("database.sqlite")).expect("raw open");
        conn.execute("UPDATE schema_migration SET checksum = 'tampered-deadbeef' WHERE version = 1", [])
            .expect("tamper checksum");
    }

    let err = match Store::open(StoreConfig::new(&root)) {
        Ok(_) => panic!("tampered checksum must fail"),
        Err(e) => e,
    };
    assert!(matches!(err, StoreError::MigrationChecksumMismatch { version: 1, .. }));

    // Also verify apply_migrations_with rejects modified SQL text for an applied version.
    let tmp2 = TempDir::new().expect("tempdir 2");
    let mut conn2 = Connection::open(tmp2.path().join("m2.sqlite")).expect("open m2");
    apply_migrations_with(&mut conn2, MIGRATIONS).expect("apply v1");
    let mut altered = MIGRATIONS.to_vec();
    altered[0] = Migration { version: 1, sql: "CREATE TABLE dummy(id TEXT PRIMARY KEY);" };
    let err2 = apply_migrations_with(&mut conn2, &altered).expect_err("altered sql must fail");
    assert!(matches!(err2, StoreError::MigrationChecksumMismatch { version: 1, .. }));
}
