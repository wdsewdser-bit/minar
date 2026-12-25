//! The size of pages, and how contents that do not fit are read.

use super::*;

#[test]
fn unrelated_history_empty_and_latest_subscriptions_do_not_read_event_bodies() {
    let f = Fixture::new();
    history(&f, "unrelated", 2048, 8 * 1024);
    history(&f, "s-a", 80, 16 * 1024);
    let empty = Subscribe { session_ids: vec![], include_global: false, mode: "baseline".into(), cursor: None };
    let b = f.begin(&f.admin, empty).unwrap();
    assert_eq!(b.subscription.metrics.rows_read, 0);
    assert_eq!(b.subscription.metrics.decoded_bytes, 0);
    assert!(!b.subscription.replay_pending());
    bounded_batch(&b.subscription, &b.notifications);
    let mut latest = f.request(
        "resume",
        Some(f.cursor(&f.begin(&f.admin, f.request("baseline", None)).unwrap().subscription.key, 2128)),
    );
    let r = f.begin(&f.admin, latest.clone()).unwrap();
    assert_eq!(r.subscription.metrics.rows_read, 0);
    assert_eq!(r.subscription.metrics.decoded_bytes, 0);
    assert_eq!(r.notifications.len(), 1);
    bounded_batch(&r.subscription, &r.notifications);
    // 校验游标失败必须早于正文预算判断 / Cursor validation must fail before any body budget check.
    history(&f, "s-a", 1, 1024 * 1024);
    latest.cursor.as_mut().unwrap().gseq = "2130".into();
    assert_eq!(err_code(f.begin(&f.admin, latest)), -32013);
}

// 真实 WS 方法识别、read scope 和分块上限 / Real WebSocket method recognition, read scope and chunk limit.
#[tokio::test]
async fn message_content_is_advertised_and_readable() {
    let f = Fixture::new();
    let text = "x".repeat(300 * 1024);
    let blob = f.server.auth.store.put_blob(text.as_bytes(), "text/plain").unwrap();
    f.append(
        "s-a",
        "message.finalized",
        json!({"message_id":"wire-large","role":"user","content_ref":blob,"complete":true}),
    );
    let (_, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    let init = initialize(&mut ws).await;
    assert!(init["result"]["capabilities"]["methods"].as_array().unwrap().iter().any(|v| v == "message.content"));
    let result = call(
        &mut ws,
        "content",
        "message.content",
        json!({"session_id":"s-a","message_id":"wire-large","limit":1000000}),
    )
    .await;
    assert!(result["error"].is_null(), "{result}");
    assert_eq!(result["result"]["text"].as_str().unwrap().len(), 32768);
    assert_eq!(result["result"]["next_offset"], 32768);
    let missing =
        call(&mut ws, "foreign", "message.content", json!({"session_id":"other","message_id":"wire-large"})).await;
    assert_eq!(missing["error"]["code"], -32004);
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

// 投影后分页：多条普通 Blob 不能挤爆一页，300 KiB 单正文仍可推进 / Page expanded blobs and advance past a 300 KiB body.
#[test]
fn expanded_blobs_are_paged_and_an_oversized_body_stays_readable() {
    let f = Fixture::new();
    let texts = ["a".repeat(130 * 1024), "b".repeat(130 * 1024), "界".repeat(110 * 1024)];
    for (i, text) in texts.iter().enumerate() {
        let message = json!({"id":format!("large-{i}"),"seq":i+1,"role":"user","blocks":[{"type":"text","text":text}],
            "extracted_notes":[],"skeletal_summary":"large","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]});
        let blob = f.server.auth.store.put_blob(message.to_string().as_bytes(), "application/json").unwrap();
        f.append(
            "s-a",
            "message.finalized",
            json!({"message_id":format!("large-{i}"),"role":"user","content_ref":blob,"complete":true}),
        );
    }
    let plain = "plain-body".repeat(40 * 1024);
    let blob = f.server.auth.store.put_blob(plain.as_bytes(), "text/plain").unwrap();
    f.append(
        "s-a",
        "message.finalized",
        json!({"message_id":"plain-large","role":"assistant","content_ref":blob,"text":plain,"complete":false}),
    );
    f.append("s-a", "provider.warning", json!({"message":"after oversized text"}));
    for mode in ["baseline", "resume"] {
        let key = f.begin(&f.admin, f.request("baseline", None)).unwrap().subscription.key;
        let cursor = if mode == "resume" { Some(f.cursor(&key, 0)) } else { None };
        let begin = f.begin(&f.admin, f.request(mode, cursor)).unwrap();
        let mut sub = begin.subscription;
        let mut all = begin.notifications;
        bounded_batch(&sub, &all);
        let mut polls = 0;
        while sub.replay_pending() {
            let batch = f.server.dispatcher.poll(&mut sub).unwrap();
            bounded_batch(&sub, &batch);
            all.extend(batch);
            polls += 1;
            assert!(polls < 20);
        }
        assert_eq!(sub.through, 5);
        let events: Vec<Value> = all
            .iter()
            .flat_map(|v| {
                if v["method"] == "event" {
                    vec![v["params"].clone()]
                } else {
                    v["params"]["timeline"].as_array().cloned().unwrap_or_default()
                }
            })
            .collect();
        assert_eq!(events.len(), 5);
        assert_eq!(events[0]["data"]["text"], texts[0]);
        assert_eq!(events[1]["data"]["text"], texts[1]);
        assert_eq!(events[2]["data"]["content_deferred"], true);
        assert_eq!(events[3]["data"]["content_deferred"], true);
        assert_eq!(events[4]["type"], "provider.warning");
        assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    }
    let mut offset = 0;
    let mut restored = String::new();
    loop {
        let result = f
            .server
            .dispatcher
            .message_content(json!({"session_id":"s-a","message_id":"large-2","offset":offset}))
            .unwrap();
        assert!(result.to_string().len() < 256 * 1024);
        restored.push_str(result["text"].as_str().unwrap());
        if result["next_offset"].is_null() {
            break;
        }
        offset = result["next_offset"].as_u64().unwrap();
    }
    assert_eq!(restored, texts[2]);
    assert!(f.server.dispatcher.message_content(json!({"session_id":"other","message_id":"large-2"})).is_err());
}

// 超长思考不能让在线、冷回放和历史页报 BUDGET_EXHAUSTED / Long reasoning must not exhaust live, replay or history budgets.
#[test]
fn oversized_reasoning_is_deferred_and_fully_readable() {
    let f = Fixture::new();
    let thinking = "思".repeat(320 * 1024);
    let long_text = "答".repeat(120 * 1024);
    let key = f.begin(&f.admin, f.request("baseline", None)).unwrap().subscription.key;
    let mut live = f.begin(&f.admin, f.request("resume", Some(f.cursor(&key, 0)))).unwrap().subscription;
    while live.replay_pending() {
        f.server.dispatcher.poll(&mut live).unwrap();
    }
    for (id, text) in [("short", "可见回答"), ("both", long_text.as_str())] {
        let message = json!({"id":id,"seq":1,"role":"assistant","blocks":[{"type":"reasoning","text":thinking},{"type":"text","text":text}],
            "extracted_notes":[],"skeletal_summary":"large","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]});
        let blob = f.server.auth.store.put_blob(message.to_string().as_bytes(), "application/json").unwrap();
        f.append(
            "s-a",
            "message.finalized",
            json!({"message_id":id,"role":"assistant","content_ref":blob,"complete":true}),
        );
    }
    f.append("s-a", "provider.warning", json!({"message":"after long reasoning"}));
    let check = |events: &[Value]| {
        let finals: Vec<_> = events.iter().filter(|e| e["type"] == "message.finalized").collect();
        assert_eq!(finals.len(), 2);
        for e in &finals {
            assert_eq!(e["data"]["reasoning_deferred"], true);
        }
        assert_eq!(finals[0]["data"]["text"], "可见回答");
        assert_eq!(finals[1]["data"]["content_deferred"], true);
        assert_eq!(events.last().unwrap()["type"], "provider.warning");
    };
    let unpack = |all: &[Value]| -> Vec<Value> {
        all.iter()
            .flat_map(|v| {
                if v["method"] == "event" {
                    vec![v["params"].clone()]
                } else {
                    v["params"]["timeline"].as_array().cloned().unwrap_or_default()
                }
            })
            .collect()
    };
    let mut online = Vec::new();
    loop {
        let batch = f.server.dispatcher.poll(&mut live).unwrap();
        bounded_batch(&live, &batch);
        online.extend(batch);
        if !live.replay_pending() {
            break;
        }
    }
    check(&unpack(&online));
    let begin = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = begin.subscription;
    let mut cold = begin.notifications;
    bounded_batch(&sub, &cold);
    let mut polls = 0;
    while sub.replay_pending() {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &batch);
        cold.extend(batch);
        polls += 1;
        assert!(polls < 20);
    }
    check(&unpack(&cold));
    for (field, expected) in [("reasoning", &thinking), ("text", &long_text)] {
        let mut offset = 0;
        let mut restored = String::new();
        loop {
            let result = f
                .server
                .dispatcher
                .message_content(json!({"session_id":"s-a","message_id":"both","field":field,"offset":offset}))
                .unwrap();
            restored.push_str(result["text"].as_str().unwrap());
            if result["next_offset"].is_null() {
                break;
            }
            offset = result["next_offset"].as_u64().unwrap();
        }
        assert_eq!(&restored, expected);
    }
    assert!(f
        .server
        .dispatcher
        .message_content(json!({"session_id":"s-a","message_id":"both","field":"native_items"}))
        .is_err());
}

#[tokio::test]
async fn oversized_reasoning_history_page_stays_within_frame() {
    let f = Fixture::new();
    let message = json!({"id":"m","seq":1,"role":"assistant","blocks":[{"type":"reasoning","text":"思".repeat(320 * 1024)},{"type":"text","text":"可见回答"}],
        "extracted_notes":[],"skeletal_summary":"large","source":{"kind":"core_synthetic"},"is_pinned":false,"complete":true,"native_items":[]});
    let blob = f.server.auth.store.put_blob(message.to_string().as_bytes(), "application/json").unwrap();
    f.append(
        "s-a",
        "message.finalized",
        json!({"message_id":"m","role":"assistant","content_ref":blob,"complete":true}),
    );
    let (_, token) = f.child(vec![DeviceScope::Read]);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&token), None, true).await.unwrap();
    initialize(&mut ws).await;
    for params in [json!({"session_id":"s-a"}), json!({"session_id":"s-a","recent":true})] {
        let result = call(&mut ws, "events", "session.events", params).await;
        assert!(result["error"].is_null(), "{result}");
        let event =
            result["result"]["events"].as_array().unwrap().iter().find(|e| e["type"] == "message.finalized").unwrap();
        assert_eq!(event["data"]["reasoning_deferred"], true);
        assert_eq!(event["data"]["text"], "可见回答");
    }
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}

#[test]
fn filtered_pages_and_pending_messages_have_fixed_budgets() {
    use harness_server::replay::PAGE_ROWS;
    let f = Fixture::new();
    history(&f, "other", 256, 16 * 1024);
    history(&f, "s-a", 80, 16 * 1024);
    history(&f, "another", 256, 16 * 1024);
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let h = b.acceptance["cut_gseq"].clone();
    let mut sub = b.subscription;
    bounded_batch(&sub, &b.notifications);
    assert!(sub.metrics.rows_read <= PAGE_ROWS as u64);
    assert!(sub.replay_pending());
    let mut all = b.notifications;
    let mut pages = 1;
    while sub.replay_pending() {
        let messages = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &messages);
        all.extend(messages);
        pages += 1;
        assert!(pages < 20);
    }
    let seqs: Vec<_> = all
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["timeline"].as_array().unwrap())
        .map(|e| e["seq"].as_str().unwrap().parse::<u64>().unwrap())
        .collect();
    assert_eq!(seqs, (1..=80).collect::<Vec<_>>());
    assert_eq!(all.last().unwrap()["params"]["gseq"], h);
    assert!(sub.metrics.rows_read <= 80 + pages);
    assert!(sub.metrics.decoded_bytes < 2 * 1024 * 1024);
    let r = f.begin(&f.admin, f.request("resume", Some(f.cursor(&sub.key, 256)))).unwrap();
    let mut resumed = r.subscription;
    let mut seen = event_gseq(&r.notifications);
    while resumed.replay_pending() {
        let m = f.server.dispatcher.poll(&mut resumed).unwrap();
        bounded_batch(&resumed, &m);
        seen.extend(event_gseq(&m));
    }
    assert_eq!(seen, (257..=336).collect::<Vec<_>>());
    assert!(resumed.metrics.rows_read < 100);
}

/// 行不合并时一页只用得上约一页的行；语句不能每页都按扫描上限取满再丢掉。
/// When rows do not merge a page uses about a page of rows; the statement must not fetch the
/// whole scan allowance for every page and throw it away.
#[test]
fn baseline_pages_fetch_about_what_they_deliver() {
    let f = Fixture::new();
    history(&f, "s-a", 600, 64);
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = b.subscription;
    let mut all = b.notifications;
    while sub.replay_pending() {
        all.extend(f.server.dispatcher.poll(&mut sub).unwrap());
    }
    let seqs: Vec<_> = all
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["timeline"].as_array().unwrap())
        .filter(|e| e["stream_id"] == "s-a")
        .map(|e| e["seq"].as_str().unwrap().parse::<u64>().unwrap())
        .collect();
    assert_eq!(seqs, (1..=600).collect::<Vec<_>>());
    assert!(sub.metrics.rows_read >= 600);
    assert!(
        sub.metrics.rows_requested <= 3 * sub.metrics.rows_read,
        "asked the statement for {} rows to deliver {}",
        sub.metrics.rows_requested,
        sub.metrics.rows_read
    );
}
