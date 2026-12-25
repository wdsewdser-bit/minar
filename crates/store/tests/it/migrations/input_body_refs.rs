use harness_store::{apply_migrations, apply_migrations_with, delete_session_in_tx, MIGRATIONS};
use rusqlite::Connection;
use serde_json::json;

#[test]
fn migration_backfills_both_refs_and_preserves_legacy_duplicates_until_last_delete() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut c, &MIGRATIONS[..18]).unwrap();
    c.execute_batch(
        "INSERT INTO workspace(id,path_display,path_key,created_at_ms)
         VALUES ('ws','test-path','test-path',0);
         INSERT INTO stream(id,kind,last_seq) VALUES ('a','session',2),('b','session',1);
         INSERT INTO session(id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,
                              features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
         VALUES ('a','ws','A','med','med','test','m','{}','{}','{}','idle',0,0),
                ('b','ws','B','med','med','test','m','{}','{}','{}','idle',0,0);",
    )
    .unwrap();
    for hash in ["model", "shared", "canonical"] {
        c.execute(
            "INSERT INTO blob(hash,rev_short,media_type,byte_len,storage,inline_data,created_at_ms)
                   VALUES (?1,?1,'application/json',1,'inline',X'00',0)",
            [hash],
        )
        .unwrap();
    }
    for (id, sid, seq, payload) in [
        ("aa", "a", 1, json!({"model_content_ref":{"blake3":"model"},"display_content_ref":{"blake3":"shared"}})),
        ("ab", "a", 2, json!({"model_content_ref":{"blake3":"missing"}})),
        ("ba", "b", 1, json!({"content_ref":{"blake3":"shared"},"display_content_ref":{"blake3":"shared"}})),
    ] {
        c.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                   VALUES (?1,?2,?3,'input.enqueued',1,0,?4)",
            (id, sid, seq, payload.to_string()),
        )
        .unwrap();
    }
    // Once finalized, neither session has the original Blocks blob in message.body_hash.
    c.execute(
        "INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,complete,source_event_id)
               VALUES ('ma','a','user',1,'canonical','',1,'aa'),('mb','b','user',1,'canonical','',1,'ba')",
        [],
    )
    .unwrap();
    apply_migrations(&mut c).unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute_batch(MIGRATIONS[18].sql).unwrap(); // Backfill SQL itself is idempotent as well.
    assert_eq!(c.query_row("SELECT COUNT(*) FROM event_blob", [], |r| r.get::<_, i64>(0)).unwrap(), 4);
    let root = tempfile::tempdir().unwrap();
    let tx = c.transaction().unwrap();
    assert_eq!(delete_session_in_tx(&tx, root.path(), "a", None).unwrap().deleted_blobs, 1);
    tx.commit().unwrap();
    let exists = |conn: &Connection, hash: &str| {
        conn.query_row("SELECT EXISTS(SELECT 1 FROM blob WHERE hash=?1)", [hash], |r| r.get::<_, bool>(0)).unwrap()
    };
    assert!(!exists(&c, "model"));
    assert!(exists(&c, "shared"));
    let tx = c.transaction().unwrap();
    assert_eq!(delete_session_in_tx(&tx, root.path(), "b", None).unwrap().deleted_blobs, 2);
    tx.commit().unwrap();
    assert!(!exists(&c, "shared"));
}
