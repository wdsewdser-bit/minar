use harness_store::{apply_migrations, apply_migrations_with, MIGRATIONS};
use rusqlite::Connection;

#[test]
fn migration_revokes_legacy_tool_devices_but_preserves_dedupe_references() {
    let mut c = Connection::open_in_memory().unwrap();
    let legacy_schema: Vec<_> = MIGRATIONS.iter().copied().filter(|m| m.version <= 27).collect();
    apply_migrations_with(&mut c, &legacy_schema).unwrap();
    c.execute_batch(
        "INSERT INTO device
        (id, label, client_kind, token_hash, scopes_json, created_at_ms, revoked_at_ms)
        VALUES ('bootstrap', 'harness-tools', 'native', 'tools-tok-1', '[]', 1, NULL),
               ('preflight', 'harness-tools', 'native', 'tools-pf-tok-1', '[]', 1, NULL),
               ('job', 'harness-tools', 'native', 'tools-job-tok-1', '[]', 1, NULL),
               ('daemon', 'harness-tools', 'native', 'tools-daemon-tok-1', '[]', 1, NULL),
               ('revoked', 'harness-tools', 'native', 'tools-job-tok-2', '[]', 1, 7),
               ('user-device', 'harness-tools', 'native', 'valid-user-hash', '[]', 1, NULL);
        INSERT INTO command_dedupe
        (device_id, command_id, method, params_hash, accepted_result_json, accepted_gseq, created_at_ms)
        VALUES ('job', 'command', 'job.changed', 'params', '{}', 1, 1);",
    )
    .unwrap();

    apply_migrations(&mut c).unwrap();
    let count = |sql| c.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(
        count(
            "SELECT count(*) FROM device WHERE id IN ('bootstrap','preflight','job','daemon')
                      AND revoked_at_ms IS NOT NULL AND auth_revision = 2"
        ),
        4
    );
    assert_eq!(count("SELECT count(*) FROM device WHERE id = 'user-device' AND revoked_at_ms IS NULL"), 1);
    assert_eq!(
        count("SELECT count(*) FROM device WHERE id = 'revoked' AND revoked_at_ms = 7 AND auth_revision = 1"),
        1
    );
    assert_eq!(count("SELECT count(*) FROM command_dedupe WHERE device_id = 'job'"), 1);
    assert_eq!(count("SELECT count(*) FROM pragma_foreign_key_check"), 0);
}
