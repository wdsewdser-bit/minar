//! What a subscription delivers: every event once, in order, up to the live end.

use super::*;

#[test]
fn live_deltas_bound_long_stream_bytes_and_reconstruct_every_revision() {
    use harness_types::events::LiveBlockDelta;

    let f = Fixture::new();
    let begin = |live_deltas| {
        let options = SubscribeOptions { live_deltas, ..Default::default() };
        f.server.dispatcher.begin(&f.admin, f.request("baseline", None), options).unwrap().subscription
    };
    let mut legacy = begin(false);
    let mut compact = begin(true);
    let mut current = LiveBlock {
        session_id: "s-a".into(),
        message_id: "long".into(),
        rev: "1".into(),
        text: "开始".into(),
        reasoning: "思考".into(),
        thinking_tokens: None,
        updated_at_ms: None,
    };
    f.server.dispatcher.set_live(current.clone()).unwrap();
    let poll = |sub: &mut harness_server::replay::Subscription| {
        let batch = f.server.dispatcher.poll(sub).unwrap();
        assert_eq!(batch.len(), 1, "{batch:?}");
        batch.into_iter().next().unwrap()
    };
    let first = poll(&mut compact);
    assert_eq!(first["method"], "stream.snapshot");
    let mut reconstructed: LiveBlock = serde_json::from_value(first["params"].clone()).unwrap();
    let mut compact_bytes = first.to_string().len();
    let mut snapshot_bytes = poll(&mut legacy).to_string().len();
    for rev in 2..=2144 {
        current.rev = rev.to_string();
        if rev % 4 == 0 {
            current.text.push_str("结果🙂\n");
        } else {
            current.reasoning.push_str("reasoning with a quoted \"string\" and Unicode 思考\n");
        }
        f.server.dispatcher.set_live(current.clone()).unwrap();
        let snapshot = poll(&mut legacy);
        assert_eq!(snapshot["method"], "stream.snapshot");
        let delta = poll(&mut compact);
        assert_eq!(delta["method"], "stream.delta");
        assert_eq!(delta["params"].get("text").is_some(), rev % 4 == 0);
        assert_eq!(delta["params"].get("reasoning").is_some(), rev % 4 != 0);
        compact_bytes += delta.to_string().len();
        snapshot_bytes += snapshot.to_string().len();
        let delta: LiveBlockDelta = serde_json::from_value(delta["params"].clone()).unwrap();
        assert!(reconstructed.apply_delta(delta));
        assert_eq!(reconstructed, serde_json::from_value::<LiveBlock>(snapshot["params"].clone()).unwrap());
    }
    assert_eq!(reconstructed, current);
    println!("live wire bytes (2144 revisions): snapshot={snapshot_bytes}, delta={compact_bytes}");
    assert!(compact_bytes < 2144 * 256);
    assert!(compact_bytes * 10 < snapshot_bytes);
}

#[test]
fn baseline_barrier_captures_all_live_revisions_and_acceptance_first() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "hello");
    let baseline = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    assert_eq!(baseline.acceptance["cut_gseq"], "1");
    assert_eq!(baseline.notifications[0]["method"], "subscription.snapshot");
    assert_eq!(baseline.notifications[0]["params"]["live_blocks"][0]["rev"], "1");
    assert_eq!(baseline.notifications.last().unwrap()["method"], "subscription.synced");
    let mut sub = baseline.subscription;
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    live(&f, "2", "hello world");
    let updates = f.server.dispatcher.poll(&mut sub).unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["params"]["text"], "hello world");
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
}

#[test]
fn resume_events_during_replay_and_finalize_after_cut_are_exactly_once() {
    let f = Fixture::new();
    let first = f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "partial");
    let baseline = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let second = f.append("s-a", "message.checkpoint", json!({"message_id":"m-a"}));
    let replay = f.begin(&f.admin, f.request("resume", Some(f.cursor(&baseline.subscription.key, first)))).unwrap();
    assert_eq!(event_gseq(&replay.notifications), vec![second]);
    assert_eq!(replay.notifications[1]["method"], "stream.snapshot");
    assert_eq!(replay.notifications.last().unwrap()["method"], "subscription.synced");
    // 模拟旧补发帧还在网络排队时发生提交 / Commit while old replay frames are still queued on the network.
    live(&f, "2", "complete");
    let third = f
        .server
        .dispatcher
        .commit(|s| Ok(append(s, "s-a", "message.finalized", json!({"message_id":"m-a","content_ref":"durable"}))))
        .unwrap();
    let fourth = f.append("s-a", "run.finished", json!({}));
    let mut sub = replay.subscription;
    let tail = f.server.dispatcher.poll(&mut sub).unwrap();
    assert_eq!(event_gseq(&tail), vec![third, fourth]);
    assert!(!tail.iter().any(|v| v["method"] == "stream.snapshot"));
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    let mut seen = event_gseq(&replay.notifications);
    seen.extend(event_gseq(&tail));
    assert_eq!(seen, vec![second, third, fourth]);
    assert!(f
        .server
        .dispatcher
        .set_live(LiveBlock {
            reasoning: String::new(),
            session_id: "s-a".into(),
            message_id: "m-a".into(),
            rev: "3".into(),
            text: "stale".into(),
            thinking_tokens: None,
            updated_at_ms: None,
        })
        .is_err());
}

#[test]
fn finalized_before_cut_has_no_stale_snapshot_even_for_external_store_writer() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "8", "pending");
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    f.append("s-a", "message.finalized", json!({"message_id":"m-a"}));
    let replay = f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 1)))).unwrap();
    assert_eq!(event_gseq(&replay.notifications), vec![2]);
    assert!(!replay.notifications.iter().any(|m| m["method"] == "stream.snapshot"));
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    assert_eq!(b.notifications[0]["params"]["live_blocks"], json!([]));
}

#[test]
fn concurrent_commit_around_replay_barrier_never_loses_or_duplicates() {
    let f = Fixture::new();
    f.append("s-a", "message.started", json!({"message_id":"m-a"}));
    live(&f, "1", "x");
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let store = f.server.auth.store.clone();
    let dispatcher = f.server.dispatcher.clone();
    let barrier = Arc::new(Barrier::new(2));
    let b2 = barrier.clone();
    let worker = std::thread::spawn(move || {
        b2.wait();
        for i in 0..80 {
            append(&store, "s-a", "message.checkpoint", json!({"message_id":"m-a","i":i}));
        }
        dispatcher.commit(|s| Ok(append(s, "s-a", "message.finalized", json!({"message_id":"m-a"})))).unwrap();
    });
    barrier.wait();
    let replay = f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 1)))).unwrap();
    worker.join().unwrap();
    let mut sub = replay.subscription;
    let mut replay_messages = replay.notifications;
    while sub.replay_pending() {
        replay_messages.extend(f.server.dispatcher.poll(&mut sub).unwrap());
    }
    let mut tail = f.server.dispatcher.poll(&mut sub).unwrap();
    while sub.replay_pending() {
        tail.extend(f.server.dispatcher.poll(&mut sub).unwrap());
    }
    let mut seen = event_gseq(&replay_messages);
    seen.extend(event_gseq(&tail));
    assert_eq!(seen, (2..=82).collect::<Vec<_>>());
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    let snapshots: Vec<_> = replay_messages.iter().filter(|m| m["method"] == "stream.snapshot").collect();
    if sub.through == replay.acceptance["cut_gseq"].as_str().unwrap().parse::<u64>().unwrap() {
        assert!(snapshots.is_empty());
    }
    assert!(!tail.iter().any(|m| m["method"] == "stream.snapshot"));
}

#[test]
fn subscription_keys_cursor_validation_filters_and_global_watermark() {
    let f = Fixture::new();
    f.append("s-a", "input.enqueued", json!({}));
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let key = b.subscription.key.clone();
    let mut req = f.request("baseline", None);
    req.session_ids.push("s-a".into());
    assert_eq!(f.begin(&f.admin, req).unwrap().subscription.key, key);
    let mut req = f.request("baseline", None);
    req.include_global = false;
    assert_ne!(f.begin(&f.admin, req).unwrap().subscription.key, key);
    let (reader, _) = f.child(vec![DeviceScope::Read]);
    assert_ne!(f.begin(&reader, f.request("baseline", None)).unwrap().subscription.key, key);
    assert_eq!(err_code(f.begin(&f.admin, f.request("resume", None))), -32602);
    assert_eq!(err_code(f.begin(&f.admin, f.request("baseline", Some(f.cursor(&key, 0))))), -32602);
    let mut c = f.cursor(&key, 0);
    c.log_epoch = "wrong".into();
    assert_eq!(err_code(f.begin(&f.admin, f.request("resume", Some(c)))), -32011);
    assert_eq!(err_code(f.begin(&f.admin, f.request("resume", Some(f.cursor("wrong", 0))))), -32011);
    assert_eq!(err_code(f.begin(&f.admin, f.request("resume", Some(f.cursor(&key, 3))))), -32013);
    for value in ["-1", "01", "1.0", "18446744073709551616", ""] {
        let mut c = f.cursor(&key, 0);
        c.gseq = value.into();
        assert_eq!(err_code(f.begin(&f.admin, f.request("resume", Some(c)))), -32602);
    }
    let mut sub = b.subscription;
    f.server.dispatcher.poll(&mut sub).unwrap();
    let last = f.append("s-other", "input.enqueued", json!({}));
    let tail = f.server.dispatcher.poll(&mut sub).unwrap();
    assert!(event_gseq(&tail).is_empty());
    assert_eq!(tail[0]["method"], "subscription.watermark");
    assert_eq!(tail[0]["params"]["gseq"], last.to_string());
}

#[test]
fn replay_empty_exact_h_expired_cursor_and_scope_edges() {
    let f = Fixture::new();
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    assert_eq!(b.acceptance["cut_gseq"], "0");
    let r = f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 0)))).unwrap();
    assert_eq!(r.notifications.len(), 1);
    let (sender, _) = f.child(vec![DeviceScope::Send]);
    assert_eq!(err_code(f.begin(&sender, f.request("baseline", None))), -32002);
    f.append("s-a", "input.enqueued", json!({}));
    f.append("s-a", "input.enqueued", json!({}));
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM event WHERE gseq=1", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(err_code(f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 0))))), -32012);
    assert!(f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 2)))).is_ok());
}

#[test]
fn live_revision_boundaries_and_private_management_events() {
    let f = Fixture::new();
    live(&f, "1", "a");
    for rev in ["1", "0", "-1", "18446744073709551616"] {
        assert!(f
            .server
            .dispatcher
            .set_live(LiveBlock {
                reasoning: String::new(),
                session_id: "s-a".into(),
                message_id: "m-a".into(),
                rev: rev.into(),
                text: "bad".into(),
                thinking_tokens: None,
                updated_at_ms: None,
            })
            .is_err());
    }
    live(&f, "2", "ab");
    f.append("global", "device.changed", json!({"device_id":"private"}));
    let (reader, _) = f.child(vec![DeviceScope::Read]);
    let b = f.begin(&reader, f.request("baseline", None)).unwrap();
    assert_eq!(b.notifications[0]["params"]["timeline"], json!([]));
    assert_eq!(b.acceptance["cut_gseq"], "2");
}

#[test]
fn replay_retention_of_entire_log_preserves_high_water_mark() {
    let f = Fixture::new();
    f.append("s-a", "input.enqueued", json!({}));
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    f.server
        .auth
        .store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM event", [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(err_code(f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 0))))), -32012);
    let mut r = f.begin(&f.admin, f.request("resume", Some(f.cursor(&b.subscription.key, 1)))).unwrap();
    assert_eq!(r.acceptance["cut_gseq"], "1");
    let next = f.append("s-a", "input.enqueued", json!({}));
    assert_eq!(next, 2);
    assert_eq!(event_gseq(&f.server.dispatcher.poll(&mut r.subscription).unwrap()), vec![2]);
}

#[test]
fn live_snapshots_are_frozen_and_split_across_bounded_chunks() {
    let f = Fixture::new();
    for i in 0..6 {
        f.server
            .dispatcher
            .set_live(LiveBlock {
                reasoning: String::new(),
                session_id: "s-a".into(),
                message_id: format!("m-{i}"),
                rev: "1".into(),
                text: "l".repeat(100 * 1024),
                thinking_tokens: None,
                updated_at_ms: None,
            })
            .unwrap();
    }
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = b.subscription;
    assert!(sub.replay_pending());
    let mut messages = b.notifications;
    f.server
        .dispatcher
        .set_live(LiveBlock {
            reasoning: String::new(),
            session_id: "s-a".into(),
            message_id: "m-0".into(),
            rev: "2".into(),
            text: "changed".into(),
            thinking_tokens: None,
            updated_at_ms: None,
        })
        .unwrap();
    while sub.replay_pending() {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &batch);
        messages.extend(batch);
    }
    let blocks: Vec<_> = messages
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["live_blocks"].as_array().unwrap())
        .collect();
    assert_eq!(blocks.len(), 6);
    assert!(blocks.iter().all(|b| b["rev"] == "1"));
    let changes = f.server.dispatcher.poll(&mut sub).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["params"]["rev"], "2");
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
}

#[test]
fn tail_pages_hold_watermark_until_all_events_and_fail_closed_for_single_oversized_row() {
    let f = Fixture::new();
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = b.subscription;
    history(&f, "s-a", 80, 16 * 1024);
    let mut all = Vec::new();
    let first = f.server.dispatcher.poll(&mut sub).unwrap();
    assert!(!first.iter().any(|v| v["method"] == "subscription.watermark"));
    assert_eq!(sub.through, 0);
    bounded_batch(&sub, &first);
    all.extend(first);
    while sub.replay_pending() {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        bounded_batch(&sub, &batch);
        all.extend(batch);
    }
    assert_eq!(event_gseq(&all), (1..=80).collect::<Vec<_>>());
    assert_eq!(all.last().unwrap()["method"], "subscription.watermark");
    assert_eq!(sub.through, 80);
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());
    history(&f, "s-a", 1, 300 * 1024);
    assert_eq!(err_code(f.server.dispatcher.poll(&mut sub)), -32008);
}

#[test]
fn a_full_page_is_the_last_one_when_only_other_sessions_follow() {
    let f = Fixture::new();
    let rows = harness_server::replay::PAGE_ROWS;
    history(&f, "s-a", rows, 0);
    history(&f, "other", 1, 0);
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    assert!(!b.subscription.replay_pending());
    let [chunk, synced] = b.notifications.as_slice() else { panic!("{:?}", b.notifications) };
    assert_eq!(chunk["params"]["timeline"].as_array().unwrap().len(), rows);
    assert_eq!(chunk["params"]["complete"], true);
    assert_eq!(synced["method"], "subscription.synced");
    assert_eq!(synced["params"]["gseq"], (rows + 1).to_string());
}

#[test]
fn a_listed_session_reaches_the_subscriptions_that_follow_the_global_stream() {
    let f = Fixture::new();
    let global = Subscribe { session_ids: vec![], include_global: true, mode: "baseline".into(), cursor: None };
    let mut sub = f.begin(&f.admin, global).unwrap().subscription;
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());

    let store = &f.server.auth.store;
    store
        .write_with(|tx, _| {
            harness_server::replay::list_session_in_tx(tx, "listed", "ses_new", "desktop session", 1000)
        })
        .unwrap();

    let updates = f.server.dispatcher.poll(&mut sub).unwrap();
    let listed: Vec<_> =
        updates.iter().filter(|m| m["method"] == "event" && m["params"]["type"] == "session.listed").collect();
    assert_eq!(listed.len(), 1, "{updates:?}");
    assert_eq!(listed[0]["params"]["stream_id"], "global");
    assert_eq!(listed[0]["params"]["data"], json!({"session_id": "ses_new", "title": "desktop session"}));
    assert!(f.server.dispatcher.poll(&mut sub).unwrap().is_empty());

    let only_session = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    assert!(only_session.notifications.iter().all(|m| m["params"]["type"] != "session.listed"));
}

// 回合 A 收尾只能清理 A 自己的活块，已自动启动的排队回合 B 的活块要保留（W17p2 r2 P2）。
// Finalizing turn A clears only A's live block; the auto-started queued turn B keeps its snapshot.
#[test]
fn finalizing_one_turn_keeps_the_next_queued_turn_live_block() {
    let f = Fixture::new();
    for (mid, text) in [("m-a", "turn A partial"), ("m-b", "turn B partial")] {
        f.server
            .dispatcher
            .set_live(LiveBlock {
                reasoning: String::new(),
                session_id: "s-a".into(),
                message_id: mid.into(),
                rev: "1".into(),
                text: text.into(),
                thinking_tokens: None,
                updated_at_ms: None,
            })
            .unwrap();
    }
    assert_eq!(f.server.dispatcher.live_message_ids("s-a"), vec!["m-a".to_owned(), "m-b".to_owned()]);
    f.server.dispatcher.clear_live_message("s-a", "m-a").unwrap();
    assert_eq!(f.server.dispatcher.live_message_ids("s-a"), vec!["m-b".to_owned()]);
}

#[test]
fn baseline_coalesces_adjacent_parts_without_losing_text_or_cursor() {
    let f = Fixture::new();
    f.server.auth.store.write_with(|tx, _| {
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES ('s-a','session')", [])?;
        let mut q = tx.prepare("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,'s-a',?2,'message.part',1,?2,?3)")?;
        for i in 0..3000u64 {
            let kind = if i < 2500 { "reasoning" } else { "text" };
            q.execute((format!("part-{i}"), i + 1, json!({"message_id":"m","step_id":"s","kind":kind,"text":format!("{i};")}).to_string()))?;
        }
        tx.execute("UPDATE stream SET last_seq=3000 WHERE id='s-a'", [])?;
        Ok(())
    }).unwrap();
    let b = f.begin(&f.admin, f.request("baseline", None)).unwrap();
    let mut sub = b.subscription;
    let mut all = b.notifications;
    let mut pages = 1;
    while sub.replay_pending() {
        all.extend(f.server.dispatcher.poll(&mut sub).unwrap());
        pages += 1;
        assert!(pages < 8, "3000 deltas must not take one round trip per 32");
    }
    let events: Vec<Value> = all
        .iter()
        .filter(|v| v["method"] == "subscription.snapshot")
        .flat_map(|v| v["params"]["timeline"].as_array().unwrap().clone())
        .collect();
    assert!(events.len() < 20, "{}", events.len());
    let mut next = 1;
    let mut text = String::new();
    for event in &events {
        text.push_str(event["data"]["text"].as_str().unwrap());
        let seq: u64 = event["seq"].as_str().unwrap().parse().unwrap();
        assert!(seq >= next);
        next = seq + 1;
    }
    assert_eq!(next, 3001);
    assert_eq!(text, (0..3000).map(|i| format!("{i};")).collect::<String>());
    assert_eq!(
        events
            .iter()
            .filter(|e| e["data"]["kind"] == "text")
            .map(|e| e["data"]["text"].as_str().unwrap().matches(';').count())
            .sum::<usize>(),
        500
    );
}

#[test]
fn lagging_subscription_reaches_terminal_after_thousands_of_message_parts() {
    let f = Fixture::new();
    f.append("s-a", "run.started", json!({"run_id":"long-run"}));
    let mut sub = f.begin(&f.admin, f.request("baseline", None)).unwrap().subscription;
    const PARTS: u64 = 6000;
    f.server.auth.store.write_with(|tx, _| {
        let mut q = tx.prepare("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json) VALUES (?1,'s-a',?2,'message.part',1,1000,?3)")?;
        let data = json!({"message_id":"long-message","step_id":"long-step","kind":"text","text":"a small chunk"}).to_string();
        for i in 0..PARTS {
            q.execute((format!("part-{i}"), i + 2, &data))?;
        }
        tx.execute("UPDATE stream SET last_seq=?1 WHERE id='s-a'", [PARTS + 1])?;
        Ok(())
    }).unwrap();
    let body = f.server.auth.store.put_blob(b"long answer", "text/plain").unwrap();
    f.append("s-a", "message.finalized", json!({"message_id":"long-message","role":"assistant","content_ref":body}));
    let terminal = f.append("s-a", "run.finished", json!({"run_id":"long-run","status":"succeeded"}));

    let mut received = 0;
    let mut saw_finalized = false;
    let mut saw_terminal = false;
    while sub.through < terminal {
        let batch = f.server.dispatcher.poll(&mut sub).unwrap();
        assert!(!batch.is_empty(), "the tail must keep advancing");
        bounded_batch(&sub, &batch);
        for frame in batch {
            let event = &frame["params"];
            match event["type"].as_str() {
                Some("message.part") => {
                    received += 1;
                    assert_eq!(event["seq"], (received + 1).to_string());
                }
                Some("message.finalized") => {
                    assert_eq!(received, PARTS);
                    assert_eq!(event["data"]["order_source"], "durable_parts");
                    assert_eq!(event["data"]["parts_deferred"], true);
                    assert!(event["data"].get("parts").is_none());
                    assert_eq!(event["data"]["text"], "long answer");
                    saw_finalized = true;
                }
                Some("run.finished") => {
                    assert!(saw_finalized);
                    assert_eq!(event["data"]["status"], "succeeded");
                    saw_terminal = true;
                }
                _ => {}
            }
        }
    }
    assert_eq!(received, PARTS);
    assert!(saw_terminal);
}

#[test]
fn content_cursor_observes_unicode_and_invalidation_on_newer_event() {
    let f = Fixture::new();
    let d = &f.server.dispatcher;
    let append = |text: &str| {
        let blob = f.server.auth.store.put_blob(text.as_bytes(), "text/plain").unwrap();
        f.append(
            "s-a",
            "message.finalized",
            json!({"message_id":"unicode","role":"assistant","content_ref":blob,"complete":true}),
        );
    };
    let page =
        |offset: u64| d.message_content(json!({"session_id":"s-a","message_id":"unicode","offset":offset,"limit":2}));
    append("简🦀z文😀");
    assert_eq!(page(0).unwrap(), json!({"text":"简🦀","next_offset":2}));
    assert_eq!(page(2).unwrap(), json!({"text":"z文","next_offset":4}));
    append("新版本到改");
    assert_eq!(page(4).unwrap(), json!({"text":"改","next_offset":null}));
    assert_eq!(page(5).unwrap(), json!({"text":"","next_offset":null}));
    assert!(page(6).is_err());
    assert!(page(u64::MAX).is_err());
}
