//! The baseline of a page over the WebSocket: its window, its compact form and its pages.

use super::*;

#[tokio::test]
async fn timeline_window_keeps_legacy_wire_and_pages_back_without_loss() {
    let f = Fixture::new();
    let sid = "s-a";
    let big = "界個🦀 line\n".repeat(3800);
    let mut expected_tool_seq = 0;
    f.append(sid, "session.created", json!({"title":"Large synthetic session"}));
    for turn in 0..73 {
        f.append(sid, "input.enqueued", json!({"input_id":format!("i-{turn}"), "text":"question"}));
        for step in 0..6 {
            let output = if step == 0 { big.clone() } else { "tool output line\n".repeat(120) };
            let seq = f.append(
                sid,
                "tool.state",
                json!({
                    "call_id": format!("{turn}-{step}"), "name":"read", "state":"completed", "output": output,
                    "display":{"kind":"detail", "body": [1, "二"]}, "error": null
                }),
            );
            if step == 0 {
                expected_tool_seq = seq;
            }
            f.append(sid, "context.bridge_action", json!({"description":"bridge internals ".repeat(190)}));
            f.append(
                sid,
                "message.finalized",
                json!({"message_id":format!("m-{turn}-{step}"),"role":"assistant","text":"answer"}),
            );
            f.append(sid, "note.recorded", json!({"note_id":format!("n-{turn}-{step}"),"content":"note"}));
        }
    }
    let running = Running::start(&f).await;
    let mut old = running.connect(Some(&f.token), None, true).await.unwrap();
    let mut web = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut old).await;
    replay_features(&mut web, &["timeline_window_v1"]).await;
    let params = json!({"session_ids":[sid],"include_global":false,"mode":"baseline"});
    let old_accept = call(&mut old, "subscribe", "event.subscribe", params.clone()).await;
    assert!(old_accept.get("result").is_some());
    let (legacy, legacy_boundary, legacy_bytes) = baseline_until_synced(&mut old).await;
    let new_accept = call(&mut web, "subscribe", "event.subscribe", params).await;
    assert!(new_accept.get("result").is_some());
    let (recent, mut earlier, recent_bytes) = baseline_until_synced(&mut web).await;
    println!("first-screen WebSocket JSON payload: {legacy_bytes} B legacy / {recent_bytes} B timeline window ({} total events / {} baseline events)", legacy.len(), recent.len());
    assert!(recent_bytes * 3 < legacy_bytes);
    assert_eq!(legacy.len(), 1826);
    assert_eq!(legacy_boundary, None);
    assert_eq!(recent.iter().filter(|e| e["type"] == "input.enqueued").count(), 8);
    let tool_seq = expected_tool_seq.to_string();
    let select_tool = |events: &[Value]| events.iter().find(|e| e["gseq"] == tool_seq).unwrap().clone();
    assert_eq!(select_tool(&legacy)["data"]["output"], big);
    assert!(legacy.iter().any(|e| e["type"] == "context.bridge_action" && e["data"]["description"].is_string()));
    let projected = select_tool(&recent);
    assert_eq!(projected["data"]["replay_content_deferred"], true);
    assert!(projected["data"].get("output").is_none());
    assert!(recent.iter().filter(|e| e["type"] == "context.bridge_action").all(|e| e["data"] == json!({})));
    let mut offset = 0;
    let mut body = String::new();
    let mut content_pages = 0;
    loop {
        let reply =
            call(&mut web, "detail", "tool.content", json!({"session_id":sid,"seq":projected["seq"],"offset":offset}))
                .await;
        body.push_str(reply["result"]["text"].as_str().unwrap());
        content_pages += 1;
        let Some(next) = reply["result"]["next_offset"].as_u64() else {
            break;
        };
        assert!(next > offset);
        offset = next;
    }
    assert!(content_pages > 1);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"output":big,"display":{"kind":"detail","body":[1,"二"]},"error":null})
    );
    let not_tool = call(&mut web, "detail", "tool.content", json!({"session_id":sid,"seq":"1"})).await;
    assert!(not_tool.get("error").is_some());

    let ids = |events: &[Value]| {
        events.iter().map(|e| e["event_id"].as_str().unwrap().to_owned()).collect::<std::collections::BTreeSet<_>>()
    };
    let mut seen = ids(&recent);
    let mut paged = std::collections::BTreeSet::new();
    while let Some(before) = earlier.take() {
        let mut after = "0".to_string();
        let mut first = true;
        loop {
            let mut request =
                json!({"session_id":sid,"bounded":true,"timeline_v1":true,"after_seq":after,"before_seq":before});
            if first {
                request["recent"] = json!(true);
            }
            let reply = call(&mut web, "history", "session.events", request).await;
            let result = &reply["result"];
            let events = result["events"].as_array().unwrap();
            for event in events {
                let id = event["event_id"].as_str().unwrap().to_string();
                let seq: u64 = event["seq"].as_str().unwrap().parse().unwrap();
                assert!(seq > after.parse::<u64>().unwrap() && seq < before.parse::<u64>().unwrap());
                assert!(paged.insert(id.clone()), "two history pages contain {id}");
                assert!(seen.insert(id), "history repeats an already delivered event");
            }
            if first {
                earlier = result["history_before_seq"].as_str().map(str::to_owned);
            }
            first = false;
            let Some(next) = result["next_cursor"].as_str() else {
                break;
            };
            assert!(next.parse::<u64>().unwrap() > after.parse::<u64>().unwrap());
            after = next.to_string();
        }
    }
    assert_eq!(seen, ids(&legacy));
    drop(web);
    drop(old);
    running.stop().await;
}

#[tokio::test]
async fn compact_baseline_is_opt_in_and_preserves_used_payloads_and_order() {
    let f = Fixture::new();
    let sid = "s-a";
    let reasoning = "🦀 one more inference step ".repeat(32);
    let partial_text = "original stream with markup ".repeat(20);
    let visible_text = "final formatted text ".repeat(25);
    let context = json!({"context_tokens":4,"context_window":40,"used_percent":10,"source":"reported_canonical","observed_at_ms":100});
    let note = json!({"note_id":"keep-note","kind":"progress","content":"ledger"});
    let tool_display = json!({"kind":"generic","body":"shown"});
    for turn in 0..8 {
        f.append(sid, "input.enqueued", json!({"input_id":format!("i{turn}"),"text":"question"}));
        for step in 0..12 {
            let message = format!("m-{turn}-{step}");
            f.append(sid, "message.part", json!({"message_id":message,"kind":"reasoning","text":reasoning}));
            for n in 0..4 {
                f.append(sid, "tool.state", json!({"call_id":format!("{turn}-{step}-{n}"),"name":"run_code","state":"completed",
                    "display":tool_display,"output":"shown", "images":[{"id":"keep"}],"h_summary":{"detail":"tool batch counters ".repeat(24)}}));
                f.append(sid, "job.changed", json!({"job_id":format!("fg-{turn}-{step}-{n}"),"background":false,"command_summary":"foreground only ".repeat(18)}));
                f.append(
                    sid,
                    "usage.recorded",
                    json!({"detail":"metering internals ".repeat(21),"cache_ttl_remaining_ms":4100}),
                );
                f.append(sid, "decision.completed", json!({"details":"audit ".repeat(45)}));
                f.append(sid, "file.change", json!({"path":"internal/path.txt","diff":"a line ".repeat(22)}));
            }
            f.append(sid, "message.part", json!({"message_id":message,"kind":"text","text":partial_text}));
            f.append(
                sid,
                "message.finalized",
                json!({"message_id":message,"role":"assistant","text":visible_text,"reasoning":reasoning}),
            );
            f.append(sid, "context.usage", context.clone());
        }
    }
    f.append(sid, "note.recorded", note.clone());
    f.append(
        sid,
        "file.change",
        json!({"change_id":"c1","workspace_id":"w","path_key":"src/app.tsx","path":"src/App.tsx","phase":"applied",
            "before_blake3":null,"after_blake3":"ab12","call_id":"call-1","lines_added":3,"lines_removed":1}),
    );
    f.append(sid, "job.changed", json!({"job_id":"bg","background":true,"kind":"exec","state":"running","command_summary":"command","internal":"unused"}));
    f.append(
        sid,
        "job.changed",
        json!({"job_id":"bg","background":true,"state":"succeeded","output_summary":"result","internal":"unused"}),
    );
    let server = Running::start(&f).await;
    let mut compat = server.connect(Some(&f.token), None, true).await.unwrap();
    let mut modern = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut compat, &["timeline_window_v1", "baseline_resume_v1"]).await;
    replay_features(&mut modern, &["timeline_window_v1", "baseline_resume_v1", "baseline_compact_v1"]).await;
    let params = json!({"session_ids":[sid],"include_global":true,"mode":"baseline"});
    let legacy = call(&mut compat, "sub", "event.subscribe", params.clone()).await;
    let new = call(&mut modern, "sub", "event.subscribe", params).await;
    assert_eq!(legacy["result"]["cut_gseq"], new["result"]["cut_gseq"]);
    assert_ne!(legacy["result"]["subscription_key"], new["result"]["subscription_key"]);
    let (full, _, full_bytes) = baseline_until_synced(&mut compat).await;
    let (compact, _, compact_bytes) = baseline_until_synced(&mut modern).await;
    println!(
        "first-screen WebSocket JSON payload: {full_bytes} B before / {compact_bytes} B compact ({} events)",
        full.len()
    );
    assert!(compact_bytes * 4 < full_bytes * 3);
    assert_eq!(full.len(), compact.len());
    for (old, new) in full.iter().zip(&compact) {
        for key in ["type", "seq", "gseq", "event_id", "operation_id", "run_id", "at_ms"] {
            assert_eq!(old[key], new[key]);
        }
        match old["type"].as_str().unwrap() {
            "message.finalized" => {
                assert_eq!(old["data"]["reasoning"], reasoning);
                assert!(new["data"].get("reasoning").is_none());
                let reference = new["data"]["baseline_from_parts"]["reasoning"].as_str().unwrap();
                let part = full.iter().find(|part| part["gseq"] == reference).unwrap();
                assert_eq!(part["type"], "message.part");
                assert_eq!(part["data"]["message_id"], new["data"]["message_id"]);
                assert_eq!(part["data"]["text"], reasoning);
                assert_eq!(new["data"]["text"], visible_text, "non-identical final text must not be deduplicated");
            }
            "tool.state" => {
                assert!(old["data"]["h_summary"].is_object());
                assert!(new["data"].get("h_summary").is_none());
                for key in ["display", "output", "images", "call_id", "state"] {
                    assert_eq!(old["data"][key], new["data"][key]);
                }
            }
            "usage.recorded" => assert_eq!(new["data"], json!({"cache_ttl_remaining_ms":4100})),
            "job.changed" if old["data"]["background"] == true => {
                assert_eq!(new["data"]["background"], true);
                assert!(new["data"].get("internal").is_none());
                for key in ["job_id", "kind", "state", "command_summary", "output_summary"] {
                    assert_eq!(old["data"][key], new["data"][key]);
                }
            }
            "file.change" if old["data"]["phase"] == "applied" => {
                assert!(new["data"].get("workspace_id").is_none() && new["data"].get("call_id").is_none());
                for key in
                    ["change_id", "path", "phase", "before_blake3", "after_blake3", "lines_added", "lines_removed"]
                {
                    assert_eq!(old["data"][key], new["data"][key], "{key}");
                }
            }
            "job.changed" | "decision.completed" | "file.change" => assert_eq!(new["data"], json!({})),
            _ => assert_eq!(old, new),
        }
    }
    drop(compat);
    drop(modern);
    server.stop().await;
}

#[tokio::test]
async fn compact_baseline_reconnect_does_not_reference_untracked_parts() {
    let f = Fixture::new();
    let sid = "s-a";
    let reasoning = "prior reasoning ".repeat(30);
    f.append(sid, "message.part", json!({"message_id":"crossing", "kind":"reasoning", "text":reasoning}));
    for _ in 0..31 {
        f.append(sid, "example", json!({}));
    }
    f.append(sid, "message.finalized", json!({"message_id":"crossing", "reasoning":reasoning}));
    f.append(sid, "message.part", json!({"message_id":"local", "kind":"reasoning", "text":reasoning}));
    f.append(sid, "message.finalized", json!({"message_id":"local", "reasoning":reasoning}));
    let server = Running::start(&f).await;
    let features = ["baseline_resume_v1", "baseline_compact_v1"];
    let mut first = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut first, &features).await;
    let mut params = json!({"session_ids":[sid],"include_global":false,"mode":"baseline"});
    let accepted = call(&mut first, "sub", "event.subscribe", params.clone()).await;
    let first_chunk = recv(&mut first).await;
    assert_eq!(first_chunk["params"]["timeline"].as_array().unwrap().len(), 32);
    params["baseline_checkpoint"] = first_chunk["params"]["baseline_checkpoint"].clone();
    drop(first);
    let mut second = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut second, &features).await;
    assert_eq!(call(&mut second, "sub", "event.subscribe", params).await["result"], accepted["result"]);
    let (replayed, _, _) = baseline_until_synced(&mut second).await;
    assert_eq!(replayed.len(), 3);
    assert_eq!(replayed[0]["data"]["reasoning"], reasoning);
    assert!(replayed[2]["data"].get("reasoning").is_none());
    assert_eq!(replayed[2]["data"]["baseline_from_parts"]["reasoning"], replayed[1]["gseq"]);
    drop(second);
    server.stop().await;
}

#[tokio::test]
async fn timeline_window_retains_crossing_run_and_bounds_oversized_tool_rows() {
    let f = Fixture::new();
    let sid = "s-a";
    f.append(sid, "input.enqueued", json!({"input_id":"earlier"}));
    let owner = f.append(sid, "input.enqueued", json!({"input_id":"owner"}));
    let started = f.append(sid, "run.started", json!({"input_ids":["owner"]}));
    for i in 0..10 {
        f.append(sid, "input.enqueued", json!({"input_id":format!("queued-{i}")}));
    }
    let tool = f.append(sid, "tool.state", json!({"call_id":"call", "name":"read", "output":"界".repeat(90_000)}));
    f.append(sid, "run.finished", json!({"status":"completed"}));
    let server = Running::start(&f).await;
    let mut ws = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut ws, &["timeline_window_v1"]).await;
    let sub = call(
        &mut ws,
        "subscribe",
        "event.subscribe",
        json!({"session_ids":[sid],"include_global":false,"mode":"baseline"}),
    )
    .await;
    assert!(sub.get("result").is_some(), "{sub}");
    let (events, before, _) = baseline_until_synced(&mut ws).await;
    let seq = |n: u64| n.to_string();
    assert_eq!(events.first().unwrap()["gseq"], seq(owner));
    assert_eq!(before.as_deref(), events[0]["seq"].as_str());
    assert!(events.iter().any(|event| event["gseq"] == seq(started)));
    let projected = events.iter().find(|event| event["gseq"] == seq(tool)).unwrap();
    assert_eq!(projected["data"]["replay_content_deferred"], true);
    drop(ws);
    server.stop().await;
}

#[tokio::test]
async fn interrupted_baseline_resumes_at_signed_position_and_then_tails() {
    let f = Fixture::new();
    for i in 0..90 {
        f.append("s-a", "example", json!({"i":i}));
    }
    let running = Running::start(&f).await;
    let mut first = running.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut first, &["timeline_window_v1", "baseline_resume_v1"]).await;
    let subscribe = json!({"session_ids":["s-a"],"include_global":false,"mode":"baseline"});
    let accepted = call(&mut first, "subscribe", "event.subscribe", subscribe.clone()).await;
    let first_chunk = recv(&mut first).await;
    let cp = first_chunk["params"]["baseline_checkpoint"].as_str().unwrap();
    let mut already_received = first_chunk["params"]["timeline"].as_array().unwrap().clone();
    assert_eq!(already_received.len(), 32);
    drop(first);
    f.append("s-a", "example", json!({"i":90}));
    let mut next = running.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut next, &["timeline_window_v1", "baseline_resume_v1"]).await;
    let mut forged: Value = serde_json::from_str(cp).unwrap();
    forged["after"] = json!(1);
    let mut request = subscribe;
    request["baseline_checkpoint"] = json!(forged.to_string());
    assert_eq!(
        call(&mut next, "forged", "event.subscribe", request.clone()).await["error"]["message"],
        "RESET_REQUIRED"
    );
    request["baseline_checkpoint"] = json!(cp);
    let resumed = call(&mut next, "resumed", "event.subscribe", request).await;
    assert_eq!(resumed["result"], accepted["result"]);
    let first_resumed = recv(&mut next).await;
    assert_eq!(first_resumed["params"]["chunk_index"], "1");
    already_received.extend(first_resumed["params"]["timeline"].as_array().unwrap().iter().cloned());
    already_received.extend(baseline_until_synced(&mut next).await.0);
    assert_eq!(
        already_received.iter().map(|e| e["data"]["i"].as_u64().unwrap()).collect::<Vec<_>>(),
        (0..90).collect::<Vec<_>>()
    );
    let live = recv(&mut next).await;
    assert_eq!(live["method"], "event");
    assert_eq!(live["params"]["data"]["i"], 90);
    assert_eq!(recv(&mut next).await["method"], "subscription.watermark");
    drop(next);
    running.stop().await;
}

#[tokio::test]
async fn websocket_bootstrap_payload_for_45_sessions() {
    use harness_server::runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService};
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};

    let mut f = Fixture::new();
    let registry = Arc::new(ProviderRegistry::new(f.server.dispatcher.clone()));
    for i in 0..12 {
        registry.register(ProviderEntry {
            id: format!("fixture-{i}"),
            kind: "anthropic".into(),
            base_url: "https://fixture.invalid".into(),
            models: (0..8).map(|m| format!("model-{i}-{m}")).collect(),
            has_key: false,
            provider: None,
        });
    }
    let runtime = Arc::new(
        RuntimeService::new(
            f.server.auth.store.clone(),
            f.server.dispatcher.clone(),
            registry,
            vec![TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fixture-0"),
                    model_id: "model-0-0".into(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            }],
        )
        .unwrap(),
    );
    let mut ids = Vec::new();
    for i in 0..45 {
        let id = runtime
            .session_create(
                &f.admin,
                json!({"title": format!("Slow link session {i}"), "workspace_id": "default",
            "command":{"id":format!("create-fixture-{i}"),"created_at_ms":auth::now_ms()}}),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        history(&f, &id, 3, 11_500);
        if i >= 35 {
            f.server
                .auth
                .store
                .write_with({
                    let id = id.clone();
                    move |tx, _| {
                        tx.execute("UPDATE session SET state='archived' WHERE id=?1", [id])?;
                        Ok(())
                    }
                })
                .unwrap();
        }
        ids.push(id);
    }
    f.server = f.server.clone().with_runtime(runtime);
    let running = Running::start(&f).await;
    let mut totals = Vec::new();
    for legacy in [true, false] {
        let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
        let mut bytes = initialize(&mut ws).await.to_string().len();
        let mut frames = 1;
        let mut before_provider = None;
        let mut snapshots = 0;
        let mut directory_cut = Value::Null;
        let methods = if legacy {
            ["session.list", "event.subscribe", "provider.list", "tier.list"]
        } else {
            ["provider.list", "tier.list", "session.list", "event.subscribe"]
        };
        for method in methods {
            let params = if method == "event.subscribe" {
                let full = if legacy { &ids[..] } else { &ids[..1] };
                json!({"session_ids":full,"include_global":true,"mode":"baseline"})
            } else {
                json!({})
            };
            let reply = call(&mut ws, method, method, params).await;
            assert_eq!(reply["id"], method);
            assert!(reply.get("result").is_some(), "{method}: {reply}");
            bytes += reply.to_string().len();
            frames += 1;
            match method {
                "session.list" => {
                    let items = reply["result"]["items"].as_array().unwrap();
                    directory_cut = reply["result"]["directory_gseq"].clone();
                    assert_eq!(items.len(), 45);
                    assert_eq!(items.iter().filter(|item| item["archived"] == true).count(), 10);
                }
                "provider.list" => before_provider = Some(bytes),
                "event.subscribe" => loop {
                    let frame = recv(&mut ws).await;
                    let len = frame.to_string().len();
                    frames += 1;
                    bytes += len;
                    if frame["method"] == "subscription.synced" {
                        break;
                    }
                    assert_eq!(frame["method"], "subscription.snapshot");
                    snapshots += len;
                },
                _ => {}
            }
        }
        eprintln!("45-session bootstrap {}: {bytes} JSON bytes, {frames} frames, {snapshots} snapshot bytes, {} cumulative bytes at provider.list",
            if legacy { "before" } else { "after" }, before_provider.unwrap());
        totals.push(bytes);
        if !legacy {
            let gseq = f.append(&ids[1], "message.checkpoint", json!({"text":"background"}));
            let watermark = recv(&mut ws).await;
            assert_eq!(watermark["method"], "subscription.watermark");
            assert_eq!(watermark["params"]["gseq"], gseq.to_string());
            let directory = call(&mut ws, "delta", "session.list", json!({"after_gseq":directory_cut})).await;
            let changed = directory["result"]["items"].as_array().unwrap();
            assert_eq!(changed.len(), 1);
            assert_eq!(changed[0]["session_id"], ids[1]);
            assert_eq!(changed[0]["last_event_gseq"], gseq.to_string());
            assert!(changed[0].get("text").is_none());
        }
        drop(ws);
    }
    assert!(totals[0] > 1024 * 1024);
    assert!(totals[1] * 10 < totals[0]);
    running.stop().await;
}

#[tokio::test]
async fn websocket_bounded_history_pages_pin_the_cut_and_stay_below_frame_budget() {
    let f = Fixture::new();
    history(&f, "s-a", 10, 52 * 1024);
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let mut after = json!("0");
    let mut seqs = Vec::new();
    let mut pages = 0;
    loop {
        let frame = call(
            &mut ws,
            "archive",
            "session.events",
            json!({"session_id":"s-a","after_seq":after,"before_seq":"11","limit":100,"bounded":true}),
        )
        .await;
        assert!(frame.to_string().len() < harness_types::rpc::MAX_WS_FRAME_BYTES);
        let result = &frame["result"];
        assert_eq!(result["through_seq"], if pages == 0 { "10" } else { "11" });
        pages += 1;
        if pages == 1 {
            history(&f, "s-a", 1, 52 * 1024);
        }
        seqs.extend(
            result["events"]
                .as_array()
                .unwrap()
                .iter()
                .map(|event| event["seq"].as_str().unwrap().parse::<u64>().unwrap()),
        );
        after = result["next_cursor"].clone();
        if after.is_null() {
            break;
        }
    }
    assert!(pages > 1);
    assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
    drop(ws);
    running.stop().await;
}

#[tokio::test]
async fn baseline_gzip_v1_compresses_large_frames_and_preserves_legacy_clients() {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let f = Fixture::new();
    let sid = "s-a";
    let body = "Assistant response with markdown, tool output, and repeated context. ".repeat(48);
    for turn in 0..36 {
        f.append(sid, "message.part", json!({"message_id": format!("m-{turn}"), "kind": "text", "text": body}));
        f.append(
            sid,
            "message.finalized",
            json!({"message_id": format!("m-{turn}"), "role": "assistant", "text": body}),
        );
    }
    let server = Running::start(&f).await;

    let mut legacy = server.connect(Some(&f.token), None, true).await.unwrap();
    let mut modern = server.connect(Some(&f.token), None, true).await.unwrap();
    replay_features(&mut legacy, &["timeline_window_v1", "baseline_resume_v1"]).await;
    replay_features(&mut modern, &["timeline_window_v1", "baseline_resume_v1", "baseline_gzip_v1"]).await;

    let sub = json!({"session_ids": [sid], "include_global": true, "mode": "baseline"});
    let legacy_acc = call(&mut legacy, "sub", "event.subscribe", sub.clone()).await;
    let modern_acc = call(&mut modern, "sub", "event.subscribe", sub).await;
    assert_eq!(legacy_acc["result"]["cut_gseq"], modern_acc["result"]["cut_gseq"]);

    let (legacy_frames, legacy_wire_bytes) = {
        let mut frames = Vec::new();
        let mut wire_bytes = 0usize;
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(30), legacy.next()).await.unwrap().unwrap().unwrap();
            let Message::Text(text) = msg else {
                panic!("legacy client must only receive text frames, got {msg:?}");
            };
            wire_bytes += text.len();
            let val: Value = serde_json::from_str(&text).unwrap();
            let done = val["method"] == "subscription.synced";
            frames.push(val);
            if done {
                break;
            }
        }
        (frames, wire_bytes)
    };

    let (modern_frames, modern_wire_bytes, binary_count, text_count) = {
        let mut frames = Vec::new();
        let mut wire_bytes = 0usize;
        let mut binary_count = 0usize;
        let mut text_count = 0usize;
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(30), modern.next()).await.unwrap().unwrap().unwrap();
            let val: Value = match msg {
                Message::Binary(bin) => {
                    binary_count += 1;
                    wire_bytes += bin.len();
                    let mut gz = GzDecoder::new(&bin[..]);
                    let mut out = String::new();
                    gz.read_to_string(&mut out).unwrap();
                    assert!(out.len() >= 2048, "small frame should not be gzipped: {} B", out.len());
                    serde_json::from_str(&out).unwrap()
                }
                Message::Text(text) => {
                    text_count += 1;
                    wire_bytes += text.len();
                    assert!(text.len() < 2048, "large frame should be gzipped: {} B", text.len());
                    serde_json::from_str(&text).unwrap()
                }
                other => panic!("unexpected frame: {other:?}"),
            };
            let done = val["method"] == "subscription.synced";
            frames.push(val);
            if done {
                break;
            }
        }
        (frames, wire_bytes, binary_count, text_count)
    };

    assert!(binary_count >= 1, "expected at least one gzipped binary replay frame");
    assert!(text_count >= 1, "expected small subscription.synced frame to remain plain text");
    assert_eq!(legacy_frames.len(), modern_frames.len());
    for (old, new) in legacy_frames.iter().zip(&modern_frames) {
        assert_eq!(old["method"], new["method"]);
        if old["method"] == "subscription.snapshot" {
            assert_eq!(old["params"]["timeline"], new["params"]["timeline"]);
            assert_eq!(old["params"]["cut_gseq"], new["params"]["cut_gseq"]);
        } else {
            assert_eq!(old["params"]["gseq"], new["params"]["gseq"]);
        }
    }
    let ratio = modern_wire_bytes as f64 / legacy_wire_bytes as f64;
    println!(
        "baseline_gzip_v1 replay: {legacy_wire_bytes} B plain -> {modern_wire_bytes} B gzip ({:.1}% of original, {binary_count} binary / {text_count} text frames)",
        ratio * 100.0
    );
    assert!(modern_wire_bytes * 2 < legacy_wire_bytes, "expected >50% compression");

    // Large RPC response should also be gzipped when baseline_gzip_v1 is negotiated.
    legacy.send(Message::text(json!({"jsonrpc":"2.0","id":"hist","method":"session.events","params":{"session_id":sid,"limit":100,"bounded":true}}).to_string())).await.unwrap();
    let legacy_rpc = tokio::time::timeout(Duration::from_secs(30), legacy.next()).await.unwrap().unwrap().unwrap();
    let Message::Text(legacy_rpc_text) = legacy_rpc else {
        panic!("expected text RPC response");
    };

    modern.send(Message::text(json!({"jsonrpc":"2.0","id":"hist","method":"session.events","params":{"session_id":sid,"limit":100,"bounded":true}}).to_string())).await.unwrap();
    let modern_rpc = tokio::time::timeout(Duration::from_secs(30), modern.next()).await.unwrap().unwrap().unwrap();
    let Message::Binary(modern_rpc_bin) = modern_rpc else {
        panic!("expected gzipped binary RPC response");
    };
    let mut gz = GzDecoder::new(&modern_rpc_bin[..]);
    let mut modern_rpc_text = String::new();
    gz.read_to_string(&mut modern_rpc_text).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&legacy_rpc_text).unwrap(),
        serde_json::from_str::<Value>(&modern_rpc_text).unwrap()
    );
    assert!(modern_rpc_bin.len() * 2 < legacy_rpc_text.len());

    drop(legacy);
    drop(modern);
    server.stop().await;
}

#[tokio::test]
async fn websocket_large_baseline_chunks_sync_at_fixed_cut_then_deliver_concurrent_finalize() {
    let f = Fixture::new();
    history(&f, "s-a", 80, 16 * 1024);
    live(&f, "1", "at cut");
    let running = Running::start(&f).await;
    let mut ws = running.connect(Some(&f.token), None, true).await.unwrap();
    initialize(&mut ws).await;
    let acceptance = call(
        &mut ws,
        "baseline",
        "event.subscribe",
        json!({"session_ids":["s-a"],"include_global":true,"mode":"baseline"}),
    )
    .await;
    assert_eq!(acceptance["result"]["cut_gseq"], "80");
    // 切点后立即提交；不能污染正在发送的快照 / Commit after the cut without contaminating the snapshot in flight.
    live(&f, "2", "completed later");
    let finalized =
        f.server.dispatcher.commit(|s| Ok(append(s, "s-a", "message.finalized", json!({"message_id":"m-a"})))).unwrap();
    let mut seqs = Vec::new();
    let mut chunks = 0;
    let mut total_bytes = 0;
    let mut live_revs = Vec::new();
    loop {
        let m = recv(&mut ws).await;
        let len = m.to_string().len();
        assert!(len <= harness_server::replay::BATCH_BYTES);
        total_bytes += len;
        if m["method"] == "subscription.synced" {
            assert_eq!(m["params"]["gseq"], "80");
            break;
        }
        assert_eq!(m["method"], "subscription.snapshot");
        assert_eq!(m["params"]["cut_gseq"], "80");
        assert_eq!(m["params"]["chunk_index"], chunks.to_string());
        chunks += 1;
        seqs.extend(
            m["params"]["timeline"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["seq"].as_str().unwrap().parse::<u64>().unwrap()),
        );
        for b in m["params"]["live_blocks"].as_array().unwrap() {
            live_revs.push(b["rev"].clone());
        }
    }
    assert!(chunks > 1);
    assert!(total_bytes > 1024 * 1024);
    assert_eq!(seqs, (1..=80).collect::<Vec<_>>());
    assert_eq!(live_revs, vec![json!("1")]);
    let next = recv(&mut ws).await;
    assert_eq!(next["method"], "event");
    assert_eq!(next["params"]["gseq"], finalized.to_string());
    assert_eq!(next["params"]["type"], "message.finalized");
    assert_eq!(recv(&mut ws).await["method"], "subscription.watermark");
    let response = call(&mut ws, "alive", "device.list", json!({})).await;
    assert_eq!(response["id"], "alive");
    assert!(response["result"].is_object());
    ws.close(None).await.unwrap();
    drop(ws);
    running.stop().await;
}
