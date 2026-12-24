//! Conservative one-time acceptance/finalization repair, not text deduplication.
use crate::{blobs::get_blob_with_conn, StoreError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;
const MARKER: &str = "w16d_r2_duplicate_user_cleanup";

// Only create a plaintext recovery copy when a destructive repair is
// actually needed. Restrict the *empty* file before SQLite writes any data.
#[cfg(windows)]
fn protect_backup(path: &Path) -> std::io::Result<()> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SetFileSecurityW,
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        },
    };
    // OW is the file owner's SID (OWNER RIGHTS); do not inherit directory grants.
    let acl: Vec<u16> = "D:P(A;;FA;;;OW)".encode_utf16().chain(Some(0)).collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut sd = ptr::null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(acl.as_ptr(), 1, &mut sd, ptr::null_mut()) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let ok = SetFileSecurityW(path.as_ptr(), DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, sd);
        let result = if ok != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
        LocalFree(sd);
        result
    }
}

fn snapshot(conn: &Connection, root: &Path) -> Result<(), StoreError> {
    let backup = root.join("before-w16d-r2-message-cleanup.sqlite");
    // VACUUM runs outside the write transaction, so another cold opener can
    // own any existing partial (including the legacy fixed name). Only ever
    // publish or unlink a file we created exclusively for this invocation.
    let nonce: String = conn.query_row("SELECT hex(randomblob(16))", [], |row| row.get(0))?;
    let staging = backup.with_extension(format!("{nonce}.sqlite.partial"));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    drop(options.open(&staging)?);
    let result = (|| -> Result<(), StoreError> {
        #[cfg(windows)]
        protect_backup(&staging)?;
        let path =
            staging.to_str().ok_or_else(|| StoreError::InvalidArgument("non-UTF8 cleanup staging path".into()))?;
        conn.execute("VACUUM INTO ?1", [path])?;
        std::fs::OpenOptions::new().write(true).open(&staging)?.sync_all()?;
        // Never overwrite a previous recovery point or a manual replacement:
        // the marker is still missing, so add a numbered copy beside it.
        let mut attempt = 0u32;
        loop {
            let target = if attempt == 0 {
                backup.clone()
            } else {
                root.join(format!("before-w16d-r2-message-cleanup-{attempt}.sqlite"))
            };
            match std::fs::hard_link(&staging, &target) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 1000 => attempt += 1,
                result => return Ok(result?),
            }
        }
    })();
    let _ = std::fs::remove_file(&staging);
    result
}

struct Repair {
    duplicate: String,
    canonical: String,
    session: String,
}

fn repairs(tx: &Connection, root: &Path) -> Result<Vec<Repair>, StoreError> {
    let mut q = tx.prepare("WITH ordered AS (
        SELECT m.id,m.session_id,m.role,m.body_hash,e.type,e.gseq,e.run_id,
        lag(m.id) OVER (PARTITION BY m.session_id ORDER BY m.finalized_seq,m.id) AS previous_id
        FROM message m JOIN event e ON e.event_id=m.source_event_id
        ) SELECT d.id,p.id,d.session_id,d.body_hash,p.body_hash
        FROM ordered d JOIN message p ON p.id=d.previous_id
        JOIN event accepted ON accepted.event_id=p.source_event_id
        WHERE d.role='user' AND p.role='user' AND d.type='message.finalized'
        AND accepted.type='input.enqueued' AND accepted.gseq<d.gseq
        AND (json_extract(accepted.payload_json,'$.message_id') IS NULL
          OR json_extract(accepted.payload_json,'$.message_id')=p.id)
        AND EXISTS (SELECT 1 FROM event started WHERE started.stream_id=d.session_id
          AND started.type='run.started' AND started.run_id=d.run_id
          AND started.gseq>accepted.gseq AND started.gseq<d.gseq
          AND accepted.gseq>COALESCE((SELECT MAX(ended.gseq) FROM event ended WHERE ended.stream_id=d.session_id AND ended.type='run.finished' AND ended.gseq<started.gseq),0)
          AND NOT EXISTS (SELECT 1 FROM event other WHERE other.stream_id=d.session_id
            AND other.type='input.enqueued' AND other.event_id<>accepted.event_id
            AND other.gseq<d.gseq AND other.gseq>COALESCE((SELECT MAX(ended.gseq) FROM event ended
              WHERE ended.stream_id=d.session_id AND ended.type='run.finished' AND ended.gseq<started.gseq),0)))")?;
    let candidates = q
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(q);
    let mut repairs = Vec::new();
    for (duplicate, canonical, session, duplicate_hash, accepted_hash) in candidates {
        let Some(accepted) = get_blob_with_conn(tx, root, &accepted_hash)? else {
            continue;
        };
        let Some(finalized) = get_blob_with_conn(tx, root, &duplicate_hash)? else {
            continue;
        };
        let Ok(message) = serde_json::from_slice::<harness_types::Message>(&finalized) else {
            continue;
        };
        if message.id.as_str() != duplicate || message.role != harness_types::Role::User {
            continue;
        }
        let mut text = String::new();
        let mut text_only = true;
        for block in &message.blocks {
            if let harness_types::Block::Text { text: part } = block {
                text.push_str(part);
            } else {
                text_only = false;
            }
        }
        if !text_only || text.as_bytes() != accepted {
            continue;
        }
        repairs.push(Repair { duplicate, canonical, session });
    }
    Ok(repairs)
}

pub fn cleanup_duplicate_user_messages(conn: &mut Connection, root: &Path) -> Result<usize, StoreError> {
    if conn.query_row("SELECT 1 FROM meta WHERE key=?1", [MARKER], |_| Ok(())).optional()?.is_some() {
        return Ok(0);
    }
    let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if tx.query_row("SELECT 1 FROM meta WHERE key=?1", [MARKER], |_| Ok(())).optional()?.is_some() {
        return Ok(0);
    }
    let mut needed = repairs(&tx, root)?;
    if !needed.is_empty() {
        tx.rollback()?;
        snapshot(conn, root)?;
        // VACUUM INTO cannot run in a transaction; check again under the
        // write lock and never make a change based on stale reads.
        tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.query_row("SELECT 1 FROM meta WHERE key=?1", [MARKER], |_| Ok(())).optional()?.is_some() {
            return Ok(0);
        }
        needed = repairs(&tx, root)?;
    }
    let mut removed = 0;
    for Repair { duplicate, canonical, session } in needed {
        tx.execute("INSERT INTO message_alias VALUES (?1,?2,?3)", (&duplicate, &canonical, &session))?;
        tx.execute("DELETE FROM checkpoint_message WHERE message_id=?1 AND checkpoint_id IN (SELECT checkpoint_id FROM checkpoint_message WHERE message_id=?2)", (&duplicate,&canonical))?;
        tx.execute("UPDATE checkpoint_message SET message_id=?2 WHERE message_id=?1", (&duplicate, &canonical))?;
        // Keep all event IDs, sequence numbers and immutable blobs. Replays use aliases.
        tx.execute("UPDATE event SET payload_json=json_set(payload_json,'$.message_id',?2) WHERE stream_id=?3 AND type='message.finalized' AND json_extract(payload_json,'$.message_id')=?1", (&duplicate,&canonical,&session))?;
        removed += tx.execute("DELETE FROM message WHERE id=?1", [&duplicate])?;
    }
    tx.execute(
        "INSERT INTO meta(key,value_json) VALUES (?1,?2)",
        (MARKER, serde_json::json!({"removed":removed}).to_string()),
    )?;
    tx.commit()?;
    Ok(removed)
}

#[test]
fn snapshot_is_restricted_and_never_replaces_an_existing_copy() {
    let dir = tempfile::tempdir().unwrap();
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE demo(id INTEGER); INSERT INTO demo VALUES (1);").unwrap();
    snapshot(&db, dir.path()).unwrap();
    let file = dir.path().join("before-w16d-r2-message-cleanup.sqlite");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
    db.execute("INSERT INTO demo VALUES (2)", []).unwrap();
    snapshot(&db, dir.path()).unwrap();
    let count = |path: &Path| {
        Connection::open(path).unwrap().query_row("SELECT count(*) FROM demo", [], |r| r.get::<_, i64>(0)).unwrap()
    };
    assert_eq!(count(&file), 1);
    assert_eq!(count(&dir.path().join("before-w16d-r2-message-cleanup-1.sqlite")), 2);
    assert!(!file.with_extension("sqlite.partial").exists());
}

#[test]
fn snapshot_leaves_another_openers_staging_file_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE demo(id INTEGER); INSERT INTO demo VALUES (1);").unwrap();
    let file = dir.path().join("before-w16d-r2-message-cleanup.sqlite");
    let legacy = file.with_extension("sqlite.partial");
    std::fs::write(&legacy, b"in flight").unwrap();
    snapshot(&db, dir.path()).unwrap();
    assert_eq!(
        Connection::open(&file).unwrap().query_row("SELECT count(*) FROM demo", [], |r| r.get::<_, i64>(0)).unwrap(),
        1
    );
    assert_eq!(std::fs::read(legacy).unwrap(), b"in flight");
}

#[test]
fn concurrent_snapshots_publish_both_complete_recovery_points() {
    let dir = tempfile::tempdir().unwrap();
    let ready = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for id in [1, 2] {
            let ready = &ready;
            let root = dir.path();
            scope.spawn(move || {
                let db = Connection::open_in_memory().unwrap();
                db.execute("CREATE TABLE demo(id INTEGER)", []).unwrap();
                db.execute("INSERT INTO demo VALUES (?1)", [id]).unwrap();
                ready.wait();
                snapshot(&db, root).unwrap();
            });
        }
    });

    let mut ids = ["before-w16d-r2-message-cleanup.sqlite", "before-w16d-r2-message-cleanup-1.sqlite"].map(|name| {
        Connection::open_with_flags(dir.path().join(name), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT id FROM demo", [], |row| row.get::<_, i64>(0))
            .unwrap()
    });
    ids.sort();
    assert_eq!(ids, [1, 2]);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}
