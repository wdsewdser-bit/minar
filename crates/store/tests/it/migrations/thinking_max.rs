use harness_store::{apply_migrations, apply_migrations_with, MIGRATIONS};
use rusqlite::Connection;

fn seed(conn: &Connection, effort: &str) {
    conn.execute_batch(
        "INSERT INTO workspace VALUES ('w','w','w',0);
        INSERT INTO stream VALUES ('s','session',0);",
    )
    .unwrap();
    conn.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms,current_thinking) VALUES ('s','w','title','p','m','{}','{}','{}','idle',0,0,?1)", [effort]).unwrap();
    conn.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms) VALUES ('r','s',1,'xhigh','p','m',?1,'running','{}','{}',0)", [effort]).unwrap();
    conn.execute(
        "INSERT INTO tier_binding VALUES ('machine','default','xhigh','p','m',?1,'p','fallback',?1,0)",
        [effort],
    )
    .unwrap();
    conn.execute_batch("INSERT INTO stream VALUES ('child','session',0);
        INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
        SELECT 'child',workspace_id,id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms FROM session WHERE id='s';").unwrap();
}

fn check(conn: &Connection, effort: &str) {
    for sql in [
        "SELECT current_thinking FROM session WHERE id='s'",
        "SELECT thinking_level FROM run WHERE id='r'",
        "SELECT default_thinking FROM tier_binding",
        "SELECT fallback_thinking FROM tier_binding",
    ] {
        assert_eq!(conn.query_row(sql, [], |row| row.get::<_, String>(0)).unwrap(), effort);
    }
    assert_eq!(
        conn.query_row("SELECT parent_session_id FROM session WHERE id='child'", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "s"
    );
    assert_eq!(conn.pragma_query_value(None, "foreign_keys", |row| row.get::<_, i64>(0)).unwrap(), 1);
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
    assert!(conn.execute("UPDATE run SET session_id='missing'", []).is_err());
    assert!(conn.execute("UPDATE tier_binding SET tier='max'", []).is_err());
    assert!(conn.execute("UPDATE run SET thinking_level='invalid'", []).is_err());
    assert!(conn.execute("INSERT INTO run SELECT 'duplicate', session_id, epoch_no, tier, backend_id, model_id, thinking_level, state, budget_json, authorization_json, started_at_ms, ended_at_ms FROM run WHERE id='r'", []).is_err());
}

#[test]
fn fresh_database_accepts_max() {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_migrations(&mut conn).unwrap();
    seed(&conn, "max");
    check(&conn, "max");
}

#[test]
fn upgrade_preserves_xhigh_and_accepts_max() {
    let mut conn = Connection::open_in_memory().unwrap();
    let old = &MIGRATIONS[..10];
    apply_migrations_with(&mut conn, old).unwrap();
    seed(&conn, "xhigh");
    assert!(conn.execute("UPDATE run SET thinking_level='max'", []).is_err());
    apply_migrations(&mut conn).unwrap();
    check(&conn, "xhigh");
    conn.execute_batch(
        "UPDATE session SET current_thinking='max' WHERE id='s';
        UPDATE run SET thinking_level='max';
        UPDATE tier_binding SET default_thinking='max', fallback_thinking='max';",
    )
    .unwrap();
    apply_migrations(&mut conn).unwrap();
    check(&conn, "max");
    assert!(matches!(
        apply_migrations_with(&mut conn, old),
        Err(harness_store::StoreError::UnsupportedMigrationVersion { version: 11 })
    ));
}

#[test]
fn persistent_upgrade_preserves_existing_max_and_can_store_a_distinct_effort() {
    let mut conn = Connection::open_in_memory().unwrap();
    let old = &MIGRATIONS[..MIGRATIONS.partition_point(|m| m.version < 32)];
    assert_eq!(old.last().unwrap().version, 31);
    apply_migrations_with(&mut conn, old).unwrap();
    seed(&conn, "max");
    assert!(conn.execute("UPDATE run SET thinking_level='persistent'", []).is_err());
    apply_migrations(&mut conn).unwrap();
    check(&conn, "max");
    conn.execute_batch(
        "UPDATE session SET current_thinking='persistent' WHERE id='s';
        UPDATE run SET thinking_level='persistent';",
    )
    .unwrap();
    for sql in ["SELECT current_thinking FROM session WHERE id='s'", "SELECT thinking_level FROM run WHERE id='r'"] {
        assert_eq!(conn.query_row(sql, [], |row| row.get::<_, String>(0)).unwrap(), "persistent");
    }
    assert!(conn.execute("UPDATE tier_binding SET default_thinking='persistent'", []).is_err());
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
}

#[test]
fn tier_persistent_upgrade_preserves_rows_and_restricts_astra_primary() {
    let mut conn = Connection::open_in_memory().unwrap();
    let old = &MIGRATIONS[..MIGRATIONS.partition_point(|m| m.version < 36)];
    apply_migrations_with(&mut conn, old).unwrap();
    seed(&conn, "max");
    assert!(conn.execute("UPDATE tier_binding SET default_thinking='persistent'", []).is_err());
    apply_migrations(&mut conn).unwrap();
    check(&conn, "max");
    assert!(conn.execute("UPDATE tier_binding SET default_thinking='persistent'", []).is_err());
    assert!(conn.execute("UPDATE tier_binding SET primary_provider_id='chatgpt',primary_model_id='gpt-6.3-astra',default_thinking='persistent'", []).is_ok());
    assert!(conn.execute("UPDATE tier_binding SET primary_provider_id='relay'", []).is_ok());
    assert_eq!(
        conn.query_row("SELECT primary_model_id FROM tier_binding", [], |row| row.get::<_, String>(0)).unwrap(),
        "gpt-6.3-astra"
    );
    assert!(conn.execute("UPDATE tier_binding SET fallback_thinking='persistent'", []).is_err());
    assert!(conn.execute("UPDATE tier_binding SET primary_model_id='gpt-6.2-astra'", []).is_err());
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
}

#[test]
fn responses_persistent_migration_keeps_existing_native_tier() {
    let mut conn = Connection::open_in_memory().unwrap();
    let old = &MIGRATIONS[..MIGRATIONS.partition_point(|m| m.version < 37)];
    apply_migrations_with(&mut conn, old).unwrap();
    seed(&conn, "max");
    conn.execute("UPDATE tier_binding SET primary_provider_id='chatgpt',primary_model_id='gpt-6.3-astra',default_thinking='persistent'", []).unwrap();
    assert!(conn.execute("UPDATE tier_binding SET primary_provider_id='relay'", []).is_err());
    apply_migrations(&mut conn).unwrap();
    let held: (String, String) = conn
        .query_row("SELECT primary_provider_id,default_thinking FROM tier_binding", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(held, ("chatgpt".into(), "persistent".into()));
    assert!(conn.execute("UPDATE tier_binding SET primary_provider_id='relay'", []).is_ok());
    assert!(conn.execute("UPDATE tier_binding SET fallback_thinking='persistent'", []).is_err());
    assert!(conn.execute("UPDATE tier_binding SET primary_model_id='gpt-6.2-astra'", []).is_err());
    assert!(!conn.prepare("PRAGMA foreign_key_check").unwrap().exists([]).unwrap());
}
