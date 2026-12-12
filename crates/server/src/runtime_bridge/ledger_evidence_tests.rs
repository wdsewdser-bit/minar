//! Persist real notes and make requests through the Read-only RPC registry.
use super::history_search_tests::{reader, send};
use super::w11_review_tests::{command, Fixture};
use super::*;
use crate::rpc::dispatch;
use harness_context::LedgerNoteEntry;
use harness_runtime::rewind::execute_store_record_note;

fn note(f: &Fixture, sid: &str, id: &str, seq: u64, content: &str) {
    execute_store_record_note(
        &f.service.store,
        &SessionId::new(sid),
        &LedgerNoteEntry {
            id: id.into(),
            kind: "decision".into(),
            task_key: Some("t".into()),
            status: Some("done".into()),
            content: content.into(),
            evidence_seq: Some(seq),
            is_pinned: false,
        },
    )
    .unwrap();
}
fn event(f: &Fixture, sid: &str, kind: &str, body: Value) -> u64 {
    append_internal_event(
        &f.service.dispatcher,
        sid,
        kind,
        Some("receipt-run"),
        body,
        None,
        auth::now_ms(),
    )
    .unwrap()
}
fn params(sid: &str, id: &str, seq: u64) -> Value {
    json!({"session_id":sid,"note_id":id,"seq":seq.to_string()})
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn visible_evidence_after_one_hundred_handoffs_and_eviction() {
    let f = Fixture::new();
    let sid = f.create();
    let original = format!("{}🙂多余内容", "中".repeat(1199));
    send(
        &f,
        &sid,
        "first",
        &original,
        "当时的回答<note kind=\"reasoning\">隐藏笔记</note>",
    )
    .await;
    let (accepted,user,assistant,hash):(u64,u64,u64,String)=f.service.store.read_with(|db| {
        let accepted = db.query_row("SELECT seq FROM event WHERE stream_id=?1 AND type='input.enqueued'", [&sid], |r| r.get(0))?;
        let user = db.query_row("SELECT finalized_seq FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?;
        let (assistant,hash) = db.query_row("SELECT finalized_seq,body_hash FROM message WHERE session_id=?1 AND role='assistant'", [&sid], |r| Ok((r.get(0)?,r.get(1)?)))?;
        Ok((accepted,user,assistant,hash))
    }).unwrap();
    assert_ne!(accepted, user);
    let reply = format!(
        r#"新回答<note kind="decision" evidence="{assistant}">决定甲</note><note evidence="{user}">决定乙</note><note evidence="{accepted}">决定丙</note>"#
    );
    send(&f, &sid, "later", "第二次输入", &reply).await;
    let notes = f.events(&sid, "note.recorded");
    let id = |seq: u64| {
        notes.iter().find(|n| n["evidence_seq"] == seq).unwrap()["note_id"]
            .as_str()
            .unwrap()
    };
    for i in 0..100 {
        f.service
            .session_context_mutate(
                &f.admin,
                "session.compact",
                command(
                    &format!("handoff-{i}"),
                    json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"}),
                ),
            )
            .await
            .unwrap();
    }
    assert!(f.events(&sid, "context.activated").len() >= 100);
    let (server, reader) = reader(&f);
    let head = f.seq(&sid);
    for seq in [user, accepted] {
        let user = dispatch(
            &server,
            &reader,
            "ledger.evidence",
            params(&sid, id(seq), seq),
        )
        .await
        .unwrap();
        assert_eq!(user["kind"], "user", "{user}");
        assert_eq!(user["display_seq"], accepted.to_string());
        assert_eq!(user["text"], format!("{}🙂", "中".repeat(1199)));
        assert_eq!(user["truncated"], true);
        assert!(!user.to_string().contains("附件"));
    }
    let request = params(&sid, id(assistant), assistant);
    let answer = dispatch(&server, &reader, "ledger.evidence", request.clone())
        .await
        .unwrap();
    assert_eq!(answer["text"], "当时的回答", "{answer}");
    assert!(!answer.to_string().contains("隐藏"));
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE blob SET storage='evicted', inline_data=NULL, relpath=NULL WHERE hash=?1",
                [&hash],
            )?;
            Ok(())
        })
        .unwrap();
    let missing = dispatch(&server, &reader, "ledger.evidence", request)
        .await
        .unwrap();
    assert_eq!(
        missing,
        json!({"seq":assistant.to_string(),"status":"evicted"})
    );
    assert_eq!(head, f.seq(&sid));
    assert_eq!(f.model.requests.lock().unwrap().len(), 2);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_source_bridge_only_exposes_attested_receipts() {
    let f = Fixture::new();
    let sid = f.create();
    let (server, reader) = reader(&f);
    let action = |name: &str, failed: bool| {
        event(
            &f,
            &sid,
            "context.bridge_action",
            json!({
                "name":name,"input":{"path":"private-path"},"output":"private-result","is_error":failed,"mutated":true,
                "images":["private-image"],"output_refs":["private-ref"],"rationale":"private-thought"
            }),
        )
    };
    let one = action("read", false);
    let two = action("run_code", false);
    let failed = action("write", true);
    let third = action("other", false);
    let content = json!({"task_id":"t","title":"决定","text":"Decision: 已验证","status":"done",
        "evidence":[one,two,failed]})
    .to_string();
    let id = "bridge-ledger-verified";
    note(&f, &sid, id, one, &content);
    note(&f, &sid, "ordinary", one, &content);
    let head = f.seq(&sid);
    for (seq, name) in [(one, "read"), (two, "run_code")] {
        let result = dispatch(&server, &reader, "ledger.evidence", params(&sid, id, seq))
            .await
            .unwrap();
        assert_eq!(result["kind"], "tool", "{result}");
        assert_eq!(result["tool_name"], name);
        assert_eq!(result["state"], "completed");
        assert!(result["archived"].is_null());
        assert_eq!(result["mutated"], true);
        assert!(!result.to_string().contains("private"));
    }
    for (note, seq) in [(id, failed), (id, third), ("ordinary", two)] {
        let result = dispatch(&server, &reader, "ledger.evidence", params(&sid, note, seq))
            .await
            .unwrap();
        assert_eq!(result, json!({"seq":seq.to_string(),"status":"unverified"}));
    }
    assert_eq!(head, f.seq(&sid));
    assert!(f.model.requests.lock().unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn authorization_current_note_and_missing_source_fail_closed() {
    let f = Fixture::new();
    let sid = f.create();
    let (server, reader) = reader(&f);
    let other = f
        .service
        .session_create(
            &f.admin,
            command("other", json!({"workspace_id":"isolated"})),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let seq = event(
        &f,
        &sid,
        "tool.state",
        json!({"name":"read","state":"failed","display":"private","output":"private"}),
    );
    note(&f, &sid, "note", seq, "决定");
    let request = params(&sid, "note", seq);
    let denied = Device {
        scopes: vec![harness_types::DeviceScope::Send],
        ..reader.clone()
    };
    assert_eq!(
        dispatch(&server, &denied, "ledger.evidence", request.clone())
            .await
            .unwrap_err()
            .code,
        -32002
    );
    for invalid in [
        json!(seq),
        json!("0"),
        json!("012"),
        json!("9223372036854775808"),
    ] {
        let mut p = request.clone();
        p["seq"] = invalid;
        assert_eq!(
            dispatch(&server, &reader, "ledger.evidence", p)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    for foreign in [params(&other, "note", seq), params(&sid, "missing", seq)] {
        assert_eq!(
            dispatch(&server, &reader, "ledger.evidence", foreign)
                .await
                .unwrap_err()
                .code,
            -32004
        );
    }
    let result = dispatch(&server, &reader, "ledger.evidence", request.clone())
        .await
        .unwrap();
    assert_eq!(result["state"], "failed");
    assert!(!result.to_string().contains("private"));
    let owner = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "DELETE FROM event WHERE stream_id=?1 AND seq=?2",
                (&owner, seq),
            )?;
            Ok(())
        })
        .unwrap();
    let missing = dispatch(&server, &reader, "ledger.evidence", request.clone())
        .await
        .unwrap();
    assert_eq!(missing, json!({"seq":seq.to_string(),"status":"missing"}));
    let hidden = event(
        &f,
        &sid,
        "message.finalized",
        json!({"role":"system_notification","text":"private"}),
    );
    note(&f, &sid, "note", hidden, "替换决定");
    let old = dispatch(&server, &reader, "ledger.evidence", request)
        .await
        .unwrap();
    assert_eq!(old["status"], "unverified");
    let hidden = dispatch(
        &server,
        &reader,
        "ledger.evidence",
        params(&sid, "note", hidden),
    )
    .await
    .unwrap();
    assert_eq!(hidden["status"], "unsupported");
    assert!(!hidden.to_string().contains("private"));

    let private = event(
        &f,
        &other,
        "tool.state",
        json!({"name":"other","state":"completed"}),
    );
    note(&f, &other, "child", private, "子会话记录");
    let blocked = [params(&other, "child", private), params(&sid, "note", seq)];
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET parent_session_id=?2 WHERE id=?1",
                (&other, &sid),
            )?;
            tx.execute("UPDATE session SET state='deleted' WHERE id=?1", [&sid])?;
            Ok(())
        })
        .unwrap();
    for params in blocked {
        assert_eq!(
            dispatch(&server, &reader, "ledger.evidence", params)
                .await
                .unwrap_err()
                .code,
            -32004
        );
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn reverted_source_stays_labeled_without_restoring_context() {
    let f = Fixture::new();
    let sid = f.create();
    send(&f, &sid, "keep", "保留问题", "保留答案").await;
    send(&f, &sid, "discard", "撤回问题", "撤回答案").await;
    let (seq,run):(u64,String)=f.service.store.read_with(|db|Ok(db.query_row(
        "SELECT m.finalized_seq, e.run_id FROM message m JOIN event e ON e.event_id=m.source_event_id
         WHERE m.session_id=?1 AND m.role='assistant' ORDER BY m.finalized_seq DESC LIMIT 1", [&sid],|r| Ok((r.get(0)?,r.get(1)?)))?)).unwrap();
    let receipt = append_internal_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        Some(&run),
        json!({"name":"read","state":"completed"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "back",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only"}),
            ),
        )
        .await
        .unwrap();
    let (server, reader) = reader(&f);
    for (seq, kind) in [(seq, "assistant"), (receipt, "tool")] {
        note(&f, &sid, kind, seq, "决定");
        let head = f.seq(&sid);
        let result = dispatch(&server, &reader, "ledger.evidence", params(&sid, kind, seq))
            .await
            .unwrap();
        assert_eq!(result["kind"], kind, "{result}");
        assert_eq!(result["archived"], true, "{result}");
        assert_eq!(head, f.seq(&sid));
    }
}
