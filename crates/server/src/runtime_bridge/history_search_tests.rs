//! Real RPC dispatch and persisted transcript; the provider is a local scripted fixture.
use super::w11_review_tests::{command, Fixture};
use super::*;
use crate::{auth::Allowlist, rpc::dispatch, Server};
use harness_types::DeviceScope::{Read, Send};

pub(super) fn reader(f: &Fixture) -> (Server, Device) {
    let allow = Allowlist::new(vec!["127.0.0.1:1".into()], vec!["http://127.0.0.1:1".into()]).unwrap();
    // No runtime attached: the read cannot start an actor, warm a model or call a provider.
    let server = Server::new(f.service.store.clone(), allow).unwrap();
    (
        server,
        Device {
            scopes: vec![Read],
            ..f.admin.clone()
        },
    )
}

pub(super) async fn send(f: &Fixture, sid: &str, key: &str, text: &str, reply: &str) {
    let before = f.events(sid, "run.finished").len();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ReasoningDelta {
            text: "隐藏思考".into(),
        },
        ModelEvent::TextDelta { text: reply.into() },
    ]);
    let mut params = json!({"session_id":sid, "skip_prefetch":true,"content":[{"type":"text","text":text}]});
    if key == "first" {
        let file = f
            .service
            .store
            .put_attachment(
                sid,
                "att_original",
                "隐藏附件.txt",
                "text/plain",
                b"attachment body",
                auth::now_ms(),
            )
            .unwrap();
        params["attachments"] = json!([file.id]);
    }
    f.service.turn_send(&f.admin, command(key, params)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(sid, "run.finished").len() <= before {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn chinese_cross_window_cursor_and_read_only_jump() {
    let f = Fixture::new();
    let sid = f.create();
    let (server, device) = reader(&f);
    // The query is beyond both the inline input preview and the skeletal FTS summary.
    let original = format!("{}🚀跨窗测🧪试", "原文".repeat(6000));
    send(
        &f,
        &sid,
        "first",
        &original,
        "一号跨窗测🧪试<note kind=\"reasoning\">隐藏笔记</note>",
    )
    .await;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command(
                "new-window",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"}),
            ),
        )
        .await
        .unwrap();
    send(&f, &sid, "next", "另一个窗口", "🙂跨窗测🧪试 跨窗测🧪试").await;

    let through = f.seq(&sid);
    let mut params = json!({"session_id":sid,"query":"跨窗测🧪试","limit":1});
    let first = dispatch(&server, &device, "history.search", params.clone())
        .await
        .unwrap();
    assert_eq!(first["through_seq"], through);
    assert_eq!(first["hits"][0]["snippet"], "🙂跨窗测🧪试 跨窗测🧪试");
    assert_eq!(first["hits"][0]["match_start"], 2);
    assert_eq!(first["hits"][0]["match_end"], 8);
    let token = first["next_cursor"].as_str().unwrap();
    assert!(!token.contains("跨窗"));
    for invalid in [
        json!({"session_id":"another","query":"跨窗测🧪试","cursor":token}),
        json!({"session_id":sid,"query":"变更","cursor":token}),
        json!({"session_id":sid,"query":"跨窗测🧪试","cursor":format!("{token}x")}),
    ] {
        assert_eq!(
            dispatch(&server, &device, "history.search", invalid)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }

    // Appending between pages must not change the fence, repeat, or lose older hits.
    send(&f, &sid, "later", "跨窗测🧪试", "稍后到达").await;
    let head = f.seq(&sid);
    params["cursor"] = json!(token);
    params["limit"] = json!(20);
    let page = dispatch(&server, &device, "history.search", params)
        .await
        .unwrap();
    assert_eq!(page["through_seq"], through);
    assert_eq!(page["next_cursor"], Value::Null);
    assert_eq!(page["skipped_messages"], 0, "{page}");
    let hits = page["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{page}");
    assert_eq!(hits[0]["snippet"], "一号跨窗测🧪试");
    assert_eq!(hits[1]["role"], "user");
    assert!(hits[1]["snippet"].as_str().unwrap().ends_with("🚀跨窗测🧪试"));
    for hit in hits {
        let seq = hit["seq"].as_str().unwrap().parse::<u64>().unwrap();
        let local = dispatch(
            &server,
            &device,
            "session.events",
            json!({
                "session_id":sid, "after_seq":(seq-1).to_string(),"before_seq":(seq+1).to_string(),
                "bounded":true, "timeline_v1":true, "limit":1
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            local["events"][0]["data"]["message_id"], hit["message_id"],
            "{local}"
        );
        let text = dispatch(
            &server,
            &device,
            "message.content",
            json!({"session_id":sid,"message_id":hit["message_id"]}),
        )
        .await
        .unwrap();
        assert!(text["text"]
            .as_str()
            .unwrap()
            .contains(hit["snippet"].as_str().unwrap()));
    }
    for q in ["隐藏", "User file attachment:", "attachment body"] {
        let page = dispatch(
            &server,
            &device,
            "history.search",
            json!({"session_id":sid, "query":q}),
        )
        .await
        .unwrap();
        assert_eq!(page["hits"], json!([]), "{page}");
    }
    assert_eq!(head, f.seq(&sid));
    assert_eq!(f.model.requests.lock().unwrap().len(), 3);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_isolation_literal_and_reverted_labels() {
    let f = Fixture::new();
    let sid = f.create();
    let other = f
        .service
        .session_create(&f.admin, command("other", json!({"workspace_id":"isolated"})))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    send(&f, &sid, "keep", "别的", "只匹配字面").await;
    send(&f, &sid, "reverted", "回退测试", "结果%_.*").await;
    send(&f, &other, "foreign", "不应出现%_.*", "跨会话%_.*").await;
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
    let (server, device) = reader(&f);
    let params = json!({"session_id":sid,"query":"%_.*"});
    let denied = Device {
        scopes: vec![Send],
        ..device.clone()
    };
    assert_eq!(
        dispatch(&server, &denied, "history.search", params.clone())
            .await
            .unwrap_err()
            .code,
        -32002
    );
    let before = f.seq(&sid);
    let page = dispatch(&server, &device, "history.search", params.clone())
        .await
        .unwrap();
    assert_eq!(page["hits"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["hits"][0]["archived"], true);
    assert_eq!(page["hits"][0]["snippet"], "结果%_.*");
    assert_eq!(before, f.seq(&sid));

    for invalid in [
        json!({"query":"测试"}),
        json!({"session_id":"global","query":"测试"}),
        json!({"session_id":sid,"query":"  字  "}),
        json!({"session_id":sid,"query":"🙂".repeat(129)}),
        json!({"session_id":sid,"query":"测试","limit":0}),
        json!({"session_id":sid,"query":"测试","limit":51}),
    ] {
        assert_eq!(
            dispatch(&server, &device, "history.search", invalid)
                .await
                .unwrap_err()
                .code,
            -32602
        );
    }
    let private = other.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET parent_session_id=?2 WHERE id=?1",
                (&private, &sid),
            )?;
            tx.execute("UPDATE session SET state='deleted' WHERE id=?1", [&sid])?;
            Ok(())
        })
        .unwrap();
    for blocked in [params, json!({"session_id":other,"query":"%_.*"})] {
        assert_eq!(
            dispatch(&server, &device, "history.search", blocked)
                .await
                .unwrap_err()
                .code,
            -32004
        );
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_page_progress_and_fail_closed_sources() {
    let f = Fixture::new();
    let sid = f.create();
    let (server, device) = reader(&f);
    send(&f, &sid, "seed", "目标用户文本", "公开回复").await;
    let owner = sid.clone();
    let body = f
        .service
        .store
        .put_blob(b"not a valid structured body", "application/json")
        .unwrap();
    f.service.store.write_with(move |tx, _| {
        let mut seq: u64 = tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&owner], |r| r.get(0))?;
        for n in 0..270 {
            seq += 1;
            let event_id = format!("fixture-event-{n}");
            let message_id = format!("fixture-message-{n}");
            let (kind, role, data) = match n {
                0 => ("input.enqueued","user",json!({"input_id":"notice","role":"system_notification",
                    "message_id":message_id,"display_text":"目标通知"})),
                1 => ("input.enqueued","user",json!({"input_id":"model-only","message_id":message_id,
                    "text":"目标模型私有","model_content_ref":body,"content_ref":body})),
                2 => ("message.finalized","assistant",json!({"role":"assistant","message_id":message_id,
                    "text":"目标无效消息","content_ref":body})),
                _ => ("message.finalized","tool",json!({"role":"tool","message_id":message_id,"text":"目标工具"})),
            };
            tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                VALUES(?1,?2,?3,?4,1,1,?5)", (&event_id,&owner,seq,kind,data.to_string()))?;
            tx.execute("INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,complete,source_event_id)
                VALUES(?1,?2,?3,?4,?5,'目标内部摘要',1,?6)", (&message_id,&owner,role,seq,&body.blake3,&event_id))?;
        }
        tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1", (&owner,seq))?;
        Ok(())
    }).unwrap();
    let mut params = json!({"session_id":sid, "query":"目标"});
    let first = dispatch(&server, &device, "history.search", params.clone())
        .await
        .unwrap();
    assert_eq!(first["hits"], json!([]));
    assert!(first["next_cursor"].is_string());
    params["cursor"] = first["next_cursor"].clone();
    let older = dispatch(&server, &device, "history.search", params)
        .await
        .unwrap();
    assert_eq!(older["hits"].as_array().unwrap().len(), 1, "{older}");
    assert_eq!(older["hits"][0]["snippet"], "目标用户文本");
    assert_eq!(older["skipped_messages"], 2);
    assert_eq!(older["next_cursor"], Value::Null);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn byte_fence_preserves_legacy_inputs_skips_corrupt_and_oversized_bodies() {
    let f = Fixture::new();
    let sid = f.create();
    let (server, device) = reader(&f);
    let store = &f.service.store;
    let body = store
        .put_blob(
            format!("{}原始记录", "测".repeat(250_000)).as_bytes(),
            "text/plain",
        )
        .unwrap();
    let huge = store
        .put_blob(
            format!("{}原始记录", "大".repeat(360_000)).as_bytes(),
            "text/plain",
        )
        .unwrap();
    let bad = store
        .put_blob(
            format!("{}原始记录", "坏".repeat(20_000)).as_bytes(),
            "text/plain",
        )
        .unwrap();
    std::fs::write(
        store.root_dir().join("blobs").join(&bad.blake3),
        format!("{}原始记录", "错".repeat(20_000)),
    )
    .unwrap();
    let owner = sid.clone();
    store.write_with(move |tx, _| {
        let mut seq: u64 = tx.query_row("SELECT last_seq FROM stream WHERE id=?1", [&owner], |r| r.get(0))?;
        for (index, blob) in [&huge,&bad,&body,&body,&body,&body].into_iter().enumerate() {
            seq += 1;
            let id = format!("legacy-{index}");
            let payload = json!({"input_id":id,"message_id":id,"content_ref":blob});
            tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                VALUES(?1,?2,?3,'input.enqueued',1,1,?4)", (&id,&owner,seq,payload.to_string()))?;
            tx.execute("INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,complete,source_event_id)
                VALUES(?1,?2,'user',?3,?4,'',1,?1)", (&id,&owner,seq,&blob.blake3))?;
        }
        tx.execute("UPDATE stream SET last_seq=?2 WHERE id=?1", (&owner,seq))?;
        Ok(())
    }).unwrap();
    let mut params = json!({"session_id":sid, "query":"原始记录"});
    let mut found = Vec::new();
    let mut skipped = 0;
    for _ in 0..6 {
        let page = dispatch(&server, &device, "history.search", params.clone())
            .await
            .unwrap();
        skipped += page["skipped_messages"].as_u64().unwrap();
        found.extend(
            page["hits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| h["message_id"].clone()),
        );
        if page["next_cursor"].is_null() {
            break;
        }
        params["cursor"] = page["next_cursor"].clone();
    }
    assert!(
        params["cursor"].is_string(),
        "byte budget should require a second page"
    );
    assert_eq!(found, vec!["legacy-5", "legacy-4", "legacy-3", "legacy-2"]);
    assert_eq!(skipped, 2);
}
