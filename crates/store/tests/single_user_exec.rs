use harness_store::{apply_migrations, apply_migrations_with, MIGRATIONS};
use rusqlite::Connection;
#[test]
fn r2_old_device_exec_migration_is_idempotent_and_skips_revoked() {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut c, &MIGRATIONS[..2]).unwrap();
    for (id, scopes, revoked) in [
        ("phone", r#"["read","send","approve"]"#, None),
        ("already", r#"["read","exec"]"#, None),
        ("revoked", r#"["read","send"]"#, Some(123)),
    ] {
        c.execute("INSERT INTO device(id,label,client_kind,token_hash,scopes_json,created_at_ms,revoked_at_ms) VALUES (?1,?1,'web',?1,?2,0,?3)",(id,scopes,revoked)).unwrap();
    }
    apply_migrations(&mut c).unwrap();
    let snapshot = |c: &Connection| {
        let mut q = c.prepare("SELECT id,scopes_json,auth_revision,revoked_at_ms FROM device ORDER BY id").unwrap();
        q.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let first = snapshot(&c);
    apply_migrations(&mut c).unwrap();
    c.execute_batch(MIGRATIONS[2].sql).unwrap(); // The SQL itself also must be idempotent.
    assert_eq!(snapshot(&c), first);
    for (id, scopes, revision, revoked) in first {
        let scopes: Vec<String> = serde_json::from_str(&scopes).unwrap();
        assert_eq!(revision, 1, "cookies stay valid without repairing");
        if id == "revoked" {
            assert!(!scopes.iter().any(|s| s == "exec"));
            assert_eq!(revoked, Some(123));
        } else {
            assert_eq!(scopes.iter().filter(|s| s.as_str() == "exec").count(), 1);
        }
    }
}
