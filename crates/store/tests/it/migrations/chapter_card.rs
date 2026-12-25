use harness_store::{apply_migrations, apply_migrations_with, MIGRATIONS};
use harness_types::{BlobRef, ChapterId, PersistentEvent, SessionId};
use rusqlite::{params, Connection};
use serde_json::json;

#[test]
fn chapter_migration_recovers_colliding_labels_and_deduplicates_ranges() {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut conn, &MIGRATIONS[..19]).unwrap();
    conn.execute_batch(
        "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','test','test',0);
         INSERT INTO stream(id,kind,last_seq) VALUES ('a','session',40),('b','session',40),
            ('a-child1','session',40),('a-child2','session',40);
         INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,
                             features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
         VALUES ('a','ws',NULL,'A','test','m','{}','{}','{}','idle',0,0),
                ('b','ws',NULL,'B','test','m','{}','{}','{}','idle',0,0),
                ('a-child1','ws','a','Child 1','test','m','{}','{}','{}','idle',0,0),
                ('a-child2','ws','a','Child 2','test','m','{}','{}','{}','idle',0,0);",
    )
    .unwrap();
    for (sid, seq, start, event_id, blob_kind) in [
        ("a", 10, 1, "original", "valid"),
        ("a", 11, 1, "same-range", "valid"),
        ("a", 20, 12, "same-label", "valid"),
        ("a", 21, 12, "same-recovered-range", "valid"),
        ("b", 10, 1, "other-session", "valid"),
        ("a-child1", 10, 1, "child-1", "valid"),
        ("a-child2", 10, 1, "child-2", "valid"),
        ("a", 30, 22, "missing-blob", "missing"),
        ("a", 40, 31, "invalid-blob", "invalid"),
    ] {
        let end = start + 2;
        let id = "chap-ep1-1";
        let card = json!({
            "id": id, "start_seq": start, "end_seq": end, "title": "Title",
            "user_quotes": ["Use GPU"], "outcome_summary": "Summary", "token_count": 12,
        });
        let body = if blob_kind == "invalid" { b"not JSON".to_vec() } else { serde_json::to_vec(&card).unwrap() };
        let card_ref = BlobRef::from_bytes(&body, "application/json");
        if blob_kind != "missing" {
            conn.execute(
                "INSERT INTO blob(hash,rev_short,media_type,byte_len,storage,inline_data,created_at_ms)
                 VALUES (?1,?2,'application/json',?3,'inline',?4,0) ON CONFLICT(hash) DO NOTHING",
                params![card_ref.blake3, card_ref.rev_short, body.len(), body],
            )
            .unwrap();
        }
        let event = serde_json::to_value(PersistentEvent::ChapterSealed {
            chapter_id: ChapterId::new(id),
            session_id: SessionId::new(sid),
            start_seq: start,
            end_seq: end,
            title: "Title".into(),
            token_count: 12,
            card_ref,
        })
        .unwrap();
        conn.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             VALUES (?1,?2,?3,'chapter.sealed',1,1000+?3,?4)",
            params![event_id, sid, seq, event["data"].to_string()],
        )
        .unwrap();
        if blob_kind == "valid" {
            // Simulate the exact legacy writer, which silently kept only the first row.
            conn.execute(
                "INSERT OR IGNORE INTO chapter_card VALUES (?1,?2,?3,?4,'Title','[\"Use GPU\"]',
                                                            'Summary',12,?5,1000+?6)",
                params![id, sid, start, end, event_id, seq],
            )
            .unwrap();
        }
    }
    let source_events = |conn: &Connection| {
        conn.prepare("SELECT source_event_id FROM chapter_card ORDER BY session_id,start_seq")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(source_events(&conn), ["original"]);
    for _ in 0..2 {
        apply_migrations(&mut conn).unwrap();
        assert_eq!(source_events(&conn), ["original", "same-label", "child-1", "child-2", "other-session"]);
    }
    assert_eq!(
        conn.query_row(
            "SELECT title,user_quotes_json,outcome_summary,token_count,created_at_ms
             FROM chapter_card WHERE source_event_id='same-label'",
            [],
            |r| Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?
            )),
        )
        .unwrap(),
        ("Title".into(), "[\"Use GPU\"]".into(), "Summary".into(), 12, 1020),
    );
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
}
