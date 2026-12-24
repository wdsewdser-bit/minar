//! The stored state of a native conversation.

use super::*;
use crate::runtime_bridge::w11_review_tests::Fixture;

/// Make every read of a table fail the way a broken database does.
fn hide_table(store: &Store, table: &str) {
    let sql = format!("ALTER TABLE {table} RENAME TO hidden_{table}");
    store.write_with(move |tx, _| Ok(tx.execute_batch(&sql)?)).unwrap();
}

#[harness_fixture_test::test]
async fn an_unreadable_native_conversation_is_an_error_and_not_a_missing_one() {
    let f = Fixture::new();
    let store = &f.service.store;
    assert!(persist_backend_resume(store, "claude-bridge", "session", "native-1", "run"));
    claim_native_model(store, "claude-bridge", "session", "opus", false).await.unwrap();
    assert_eq!(load_backend_resume(store, "claude-bridge", "session").unwrap().as_deref(), Some("native-1"));
    assert_eq!(native_model(store, "session").unwrap().as_deref(), Some("opus"));
    assert_eq!(load_backend_resume(store, "claude-bridge", "other").unwrap(), None);
    assert_eq!(load_claude_resume_system_prompt(store, "claude-bridge", "session", "native-1").unwrap(), None);
    assert_eq!(native_model(store, "other").unwrap(), None);

    hide_table(store, "meta");

    assert!(load_backend_resume(store, "claude-bridge", "session").is_err());
    assert!(load_claude_resume_system_prompt(store, "claude-bridge", "session", "native-1").is_err());
    assert!(native_model(store, "session").is_err());
}

#[harness_fixture_test::test]
async fn session_logs_report_a_failed_read_instead_of_no_logs() {
    let f = Fixture::new();
    let sid = f.create();
    let logs = || run_code_host::session_logs_result(&f.service.store, &sid, &json!({}));
    assert!(logs().unwrap()["entries"].is_array());

    hide_table(&f.service.store, "event");

    assert!(logs().is_err());
}
