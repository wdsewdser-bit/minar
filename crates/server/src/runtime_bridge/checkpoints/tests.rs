//! The stored state of a native conversation.

use super::*;
use crate::runtime_bridge::{
    backend_streams::tests::poll_with_a_busy_writer,
    revert_target_tests::send,
    test_support::{command, Fixture},
};

/// Make every read of a table fail the way a broken database does.
fn hide_table(store: &Store, table: &str) {
    let sql = format!("ALTER TABLE {table} RENAME TO hidden_{table}");
    store.write_with(move |tx, _| Ok(tx.execute_batch(&sql)?)).unwrap();
}

#[harness_fixture_test::test]
async fn an_unreadable_native_conversation_is_an_error_and_not_a_missing_one() {
    let f = Fixture::new();
    let store = &f.service.store;
    let kind = "claude-bridge".to_owned();
    let sink = BackendCheckpointSink { store: store.clone(), session_id: "session".into(), backend_kind: kind };
    assert!(sink.save_native_ref("native-1", "run").await);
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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn revert_and_compact_never_hold_the_worker_for_the_database() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "first").await;
    send(&f, &sid, "second").await;
    let change = |method, params| f.service.session_context_mutate(&f.admin, method, params);
    for (method, mode) in [("session.compact", "skeletal_handoff"), ("session.revert", "both")] {
        let params = command(method, json!({"session_id": sid, "expected_seq": f.seq(&sid), "mode": mode}));
        let answer = poll_with_a_busy_writer(&f, change(method, params.clone()), || ()).await.unwrap();
        assert_eq!(answer["seq"], f.seq(&sid), "{method}");
        assert_eq!(change(method, params).await.unwrap(), answer, "{method}: a repeated request gets the same answer");
    }
    f.shutdown().await;
}
