use harness_store::{apply_migrations, apply_migrations_with, MIGRATIONS};
use rusqlite::Connection;

#[test]
fn existing_v7_database_adds_job_notifications_and_can_reopen() {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_migrations_with(&mut conn, &MIGRATIONS[..7]).unwrap();
    let exists = |db: &Connection| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='job_notification')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    assert!(!exists(&conn));
    apply_migrations(&mut conn).unwrap();
    assert!(exists(&conn));
    apply_migrations(&mut conn).unwrap();
}
