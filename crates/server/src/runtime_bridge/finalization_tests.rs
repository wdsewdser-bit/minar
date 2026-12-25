//! The end of a turn: notes in the answer, and an end that cannot be written.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_evidence_preserves_done_and_blocked_status() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:r#"Answer<note kind="progress" status="done" evidence="change-42">written</note><note kind="progress" status="blocked" evidence="99999">blocked</note>"#.into()}]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "evidence",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"notes"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let notes = f.events(&sid, "note.recorded");
    assert_eq!(notes[0]["status"], "done");
    assert_eq!(notes[1]["status"], "blocked");
    for n in notes {
        assert!(n["evidence_seq"].is_null());
        assert_eq!(n["evidence_status"], "unverified_evidence");
    }
    let states: Vec<String> = f
        .service
        .store
        .read_with(|c| {
            let mut q = c.prepare("SELECT status FROM ledger_note WHERE session_id=?1 ORDER BY rowid")?;
            let rows = q.query_map([&sid], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(states, vec!["done", "blocked"]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_note_attributes_do_not_rollback_finalization() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text:
        r#"Answer<note kind="progress" status="completed">kept one</note><note kind="alien" status="whatever">kept two</note>"#.into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "notes",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"notes"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "Answer");
    assert_eq!(finalized["complete"], true);
    assert_eq!(finalized["note_attribute_diagnostics"].as_array().unwrap().len(), 3);
    let notes = f.events(&sid, "note.recorded");
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0]["status"], "done");
    assert_eq!(notes[1]["kind"], "progress");
    assert_eq!(notes[0]["content"], "kept one");
    assert_eq!(notes[1]["content"], "kept two");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_finalization_records_error_and_explicit_terminal() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.store.write_with(|tx, _| { tx.execute_batch("CREATE TEMP TRIGGER reject_finalized BEFORE INSERT ON message WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT,'injected finalization failure'); END;")?; Ok(()) }).unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "kept answer".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "fail-finalize",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"fail"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["finish"], "error");
    assert_eq!(finalized["complete"], false);
    assert_eq!(finalized["text"], "kept answer");
    assert_eq!(f.events(&sid, "error.recorded").last().unwrap()["scope"], "message.finalize");
    // 这一轮只留在当前进程的内存里，重启后模型会忘记，所以要告诉用户。
    // The turn now lives only in this process; the user has to know a restart will drop it.
    assert!(f.events(&sid, "provider.warning").iter().any(|w| w["code"] == "TURN_PERSIST_SKIPPED"
        && w["message"].as_str().is_some_and(|m| m.contains("injected finalization failure"))));
}
