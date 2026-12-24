use harness_store::message_cleanup::cleanup_duplicate_user_messages;
use harness_store::{apply_migrations, Store, StoreConfig};
use rusqlite::Connection;
use serde_json::json;

fn seed(conn: &Connection, id: &str, seq: i64, role: &str, kind: &str, text: &str) {
    let bytes = if kind == "input.enqueued" {
        text.as_bytes().to_vec()
    } else {
        serde_json::to_vec(&json!({"id":id,"seq":seq,"role":role,"blocks":[{"type":"text","text":text}],"extracted_notes":[],"skeletal_summary":"","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]})).unwrap()
    };
    let hash = format!("blob-{id}");
    conn.execute("INSERT INTO blob(hash,rev_short,byte_len,media_type,storage,inline_data,created_at_ms) VALUES (?1,?1,?2,'application/json','inline',?3,0)", (&hash,bytes.len() as i64,&bytes)).unwrap();
    let event = format!("ev-{id}");
    conn.execute(
        "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,'s',?2,?3,1,0,?4)",
        (&event, seq, kind, json!({"message_id":id}).to_string()),
    )
    .unwrap();
    conn.execute("INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,complete,source_event_id) VALUES (?1,'s',?2,?3,?4,'',1,?5)", (id,role,seq,&hash,&event)).unwrap();
}

#[test]
fn r2_cleanup_only_adjacent_accepted_finalized_copies_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Connection::open(dir.path().join("database.sqlite")).unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO workspace VALUES ('w','w','w',0)", []).unwrap();
    c.execute("INSERT INTO stream VALUES ('s','session',10)", []).unwrap();
    c.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES ('s','w','test','p','m','{}','{}','{}','idle',0,0)",[]).unwrap();
    seed(&c, "accepted", 1, "user", "input.enqueued", "say hi");
    c.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES ('run-start','s',2,'run.started',1,0,'r','{}')",[]).unwrap();
    seed(&c, "copy", 3, "user", "message.finalized", "say hi");
    c.execute("UPDATE event SET run_id='r' WHERE event_id='ev-copy'", []).unwrap();
    seed(&c, "assistant", 4, "assistant", "message.finalized", "hi");
    // Legitimate repeated sends and nonmatching content must survive.
    seed(&c, "send-again", 5, "user", "input.enqueued", "say hi");
    seed(&c, "send-again-2", 6, "user", "input.enqueued", "say hi");
    seed(&c, "different", 7, "user", "message.finalized", "different");
    assert_eq!(cleanup_duplicate_user_messages(&mut c, dir.path()).unwrap(), 1);
    assert_eq!(cleanup_duplicate_user_messages(&mut c, dir.path()).unwrap(), 0);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM message", [], |r| r.get::<_, i64>(0)).unwrap(), 5);
    assert_eq!(
        c.query_row("SELECT canonical_id FROM message_alias WHERE duplicate_id='copy'", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "accepted"
    );
    let backup = Connection::open(dir.path().join("before-w16d-r2-message-cleanup.sqlite")).unwrap();
    assert_eq!(backup.query_row("SELECT COUNT(*) FROM message", [], |r| r.get::<_, i64>(0)).unwrap(), 6);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    drop(c);
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    assert_eq!(
        store
            .read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM message_alias", [], |r| r.get::<_, i64>(0))?))
            .unwrap(),
        1
    );
}

#[test]
fn r2_cleanup_survives_leftover_snapshot_files_from_an_interrupted_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Connection::open(dir.path().join("database.sqlite")).unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO workspace VALUES ('w','w','w',0)", []).unwrap();
    c.execute("INSERT INTO stream VALUES ('s','session',10)", []).unwrap();
    c.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES ('s','w','test','p','m','{}','{}','{}','idle',0,0)",[]).unwrap();
    seed(&c, "accepted", 1, "user", "input.enqueued", "say hi");
    c.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES ('run-start','s',2,'run.started',1,0,'r','{}')",[]).unwrap();
    seed(&c, "copy", 3, "user", "message.finalized", "say hi");
    c.execute("UPDATE event SET run_id='r' WHERE event_id='ev-copy'", []).unwrap();
    // A crash after the snapshot left a backup; a kill during VACUUM INTO left a staging file.
    let backup = dir.path().join("before-w16d-r2-message-cleanup.sqlite");
    std::fs::write(&backup, b"earlier recovery point").unwrap();
    std::fs::write(backup.with_extension("sqlite.partial"), b"interrupted").unwrap();
    assert_eq!(cleanup_duplicate_user_messages(&mut c, dir.path()).unwrap(), 1);
    assert_eq!(
        c.query_row("SELECT COUNT(*) FROM meta WHERE key='w16d_r2_duplicate_user_cleanup'", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(std::fs::read(&backup).unwrap(), b"earlier recovery point");
    assert_eq!(std::fs::read(backup.with_extension("sqlite.partial")).unwrap(), b"interrupted");
    let fresh = Connection::open(dir.path().join("before-w16d-r2-message-cleanup-1.sqlite")).unwrap();
    assert_eq!(fresh.query_row("SELECT COUNT(*) FROM message", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
}

#[test]
fn r2_cleanup_evidence_copy_twice() {
    let Ok(root) = std::env::var("HARNESS_CLEANUP_EVIDENCE_COPY") else {
        return;
    };
    let tmp = std::env::var_os("HARNESS_TMP_ROOT")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let tmp = tmp.canonicalize().expect("evidence temp root");
    let copy = std::path::Path::new(&root).canonicalize().expect("evidence copy");
    let relative = copy.strip_prefix(&tmp).expect("evidence must be inside the temp root");
    assert!(
        relative.iter().next().is_some_and(|name| name.to_string_lossy().starts_with("w16d-r2-cleanup-")),
        "only explicit evidence copies may be repaired"
    );
    let root = std::path::Path::new(&root);
    let mut c = Connection::open(root.join("database.sqlite")).unwrap();
    apply_migrations(&mut c).unwrap();
    let first = cleanup_duplicate_user_messages(&mut c, root).unwrap();
    let second = cleanup_duplicate_user_messages(&mut c, root).unwrap();
    assert_eq!(second, 0);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    println!("cleanup first={first}, second={second}");
}

#[test]
fn queued_identical_acceptance_cannot_steal_another_turns_finalization() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Connection::open(dir.path().join("database.sqlite")).unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO workspace VALUES ('w','w','w',0)", []).unwrap();
    c.execute("INSERT INTO stream VALUES ('s','session',10)", []).unwrap();
    c.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES ('s','w','test','p','m','{}','{}','{}','idle',0,0)",[]).unwrap();
    seed(&c, "accept-A", 1, "user", "input.enqueued", "same");
    c.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES ('start-A','s',2,'run.started',1,0,'run-A','{}')",[]).unwrap();
    seed(&c, "accept-B", 3, "user", "input.enqueued", "same");
    seed(&c, "final-A", 4, "user", "message.finalized", "same");
    c.execute("UPDATE event SET run_id='run-A' WHERE event_id='ev-final-A'", []).unwrap();
    assert_eq!(cleanup_duplicate_user_messages(&mut c, dir.path()).unwrap(), 0);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM message", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM message_alias", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
}

#[test]
fn inputs_queued_before_the_previous_run_finished_are_ambiguous_even_after_it_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = Connection::open(dir.path().join("database.sqlite")).unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO workspace VALUES ('w','w','w',0)", []).unwrap();
    c.execute("INSERT INTO stream VALUES ('s','session',10)", []).unwrap();
    c.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms) VALUES ('s','w','test','p','m','{}','{}','{}','idle',0,0)",[]).unwrap();
    seed(&c, "queued-A", 1, "user", "input.enqueued", "same");
    seed(&c, "queued-B", 2, "user", "input.enqueued", "same");
    c.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES ('previous-finished','s',3,'run.finished',1,0,'previous','{}')",[]).unwrap();
    c.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES ('current-started','s',4,'run.started',1,0,'current','{}')",[]).unwrap();
    seed(&c, "final-A", 5, "user", "message.finalized", "same");
    c.execute("UPDATE event SET run_id='current' WHERE event_id='ev-final-A'", []).unwrap();
    assert_eq!(cleanup_duplicate_user_messages(&mut c, dir.path()).unwrap(), 0);
    assert_eq!(c.query_row("SELECT COUNT(*) FROM message", [], |r| r.get::<_, i64>(0)).unwrap(), 3);
}

#[test]
fn fresh_store_does_not_leave_a_plaintext_cleanup_backup() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(StoreConfig::new(dir.path())).unwrap();
    assert!(!dir.path().join("before-w16d-r2-message-cleanup.sqlite").exists());
    assert!(!dir.path().join("before-w16d-r2-message-cleanup.sqlite.partial").exists());
    store.shutdown().unwrap();
}
