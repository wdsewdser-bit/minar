//! The history tool.

use super::*;

#[tokio::test]
async fn history_evidence_and_freshness_use_durable_session_numbers() {
    let (_dir, turn) = fixture();
    let entry = |status: &str, next_step: &str, evidence: Vec<u64>| Entry {
        task_id: "a".into(),
        title: "Test".into(),
        status: status.into(),
        text: "Read source".into(),
        next_step: next_step.into(),
        work_style: String::new(),
        standing: String::new(),
        progress_seq: None,
        anchors: vec![],
        evidence,
    };
    assert!(entry("in_progress", "", vec![]).validate().is_err());
    assert!(entry("done", "", vec![]).validate().is_err());
    assert!(entry("in_progress", "verify", vec![]).validate().is_ok());
    let mut window = Window { native: "old".into(), ..Window::default() };
    assert!(turn.voluntary(&window, true).unwrap().unwrap().contains("stale"));
    let seq = turn
        .event(
            ACTION,
            json!({"name":"run_code","input":{"code":"some code"},"output":"exact original","is_error":false}),
        )
        .unwrap();
    assert!(turn.successful_evidence(seq).unwrap());
    assert!(!turn.successful_evidence(seq + 1).unwrap());
    let failed = turn.event(ACTION, json!({"is_error":true})).unwrap();
    assert!(!turn.successful_evidence(failed).unwrap());
    let value = turn.history().answer(&json!({"action":"read","seq":seq})).unwrap();
    assert_eq!(value["records"][0]["original"]["output"], "exact original");
    assert_eq!(turn.history().answer(&json!({"action":"search","query":"EXACT"})).unwrap()["records"][0]["seq"], seq);
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    assert!(turn.fresh("old").unwrap());
    assert!(!turn.fresh("fresh").unwrap());
    turn.event(SWITCH, json!({"new_native_session":"old"})).unwrap();
    assert!(turn.voluntary(&window, true).unwrap().unwrap().contains("cooldown"));
    window.requests = 30;
    assert_eq!(turn.voluntary(&window, true).unwrap(), None);
    turn.event(ACTION, json!({"mutated":true})).unwrap();
    assert!(!turn.fresh("old").unwrap());
}

#[test]
fn history_empty_page_has_cursor_to_older_match() {
    let (_dir, turn) = fixture();
    let old = turn.event(ACTION, json!({"output":"unique match"})).unwrap();
    for _ in 0..HISTORY_SCAN_LIMIT {
        turn.event(ACTION, json!({"output":"unrelated"})).unwrap();
    }
    let page = turn.history().answer(&json!({"action":"search","query":"unique"})).unwrap();
    assert_eq!(page["records"], json!([]));
    assert_eq!(page["search_truncated"], true);
    assert!(page.get("hint").is_none(), "do not suggest changing a query mid-scan");
    let last = turn
        .history()
        .answer(&json!({"action":"search","query":"unique","before_seq":page["next_before_seq"]}))
        .unwrap();
    assert_eq!(last["records"][0]["seq"], old);
    assert_eq!(last["search_truncated"], false);
    assert!(last.get("next_before_seq").is_none());
}

#[test]
fn history_original_offsets_survive_unicode_lowercasing_and_round_trip_pages() {
    let (_dir, turn) = fixture();
    let prefix = "İK🪐".repeat(300);
    let body = format!("{prefix}{}NeEdLe.[5]{}", "字".repeat(70), "人🚀\n".repeat(1200));
    let seq = turn
        .store
        .record_message(harness_store::RecordMessageRequest {
            message_id: harness_types::MessageId::new("fixture-msg"),
            session_id: SessionId::new("s"),
            event_id: harness_types::EventId::new("fixture-event"),
            run_id: None,
            role: "assistant".into(),
            body_bytes: body.as_bytes().to_vec(),
            media_type: "text/plain".into(),
            skeletal_summary: "fixture".into(),
            rationale_text: String::new(),
            is_pinned: false,
            complete: true,
            at_ms: 1,
        })
        .unwrap()
        .seq;
    let full = turn.history().answer(&json!({"action":"read","seq":seq})).unwrap();
    assert_eq!(
        full,
        json!({"records":[{"seq":seq,"kind":"message.finalized","original":body}],"search_truncated":false})
    );
    let search = turn.history().answer(&json!({"action":"search","query":"needle.[5]"})).unwrap();
    let hit = &search["records"][0];
    assert_eq!(hit["seq"], seq);
    assert_eq!(hit["offset_bytes"], prefix.len());
    assert_eq!(hit["total_bytes"], body.len());
    let near = turn.history().answer(&json!({"action":"read","seq":seq,"offset_bytes":hit["offset_bytes"]})).unwrap();
    let excerpt = near["records"][0]["excerpt"].as_str().unwrap();
    assert!(excerpt.starts_with(hit["snippet"].as_str().unwrap()) && excerpt.contains("NeEdLe.[5]"));
    assert!(excerpt.len() <= HISTORY_PAGE_BYTES && near["records"][0].get("original").is_none());

    let mut assembled = String::new();
    let mut args = json!({"action":"read","seq":seq,"max_bytes":257});
    loop {
        let page = turn.history().answer(&args).unwrap();
        let record = &page["records"][0];
        assert_eq!(record["offset_bytes"], assembled.len());
        let text = record["excerpt"].as_str().unwrap();
        assert!(!text.is_empty() && text.len() <= 257);
        assembled.push_str(text);
        assert!(body.starts_with(&assembled));
        if record["next_offset_bytes"].is_null() {
            break;
        }
        assert_eq!(record["next_offset_bytes"], assembled.len());
        args["offset_bytes"] = record["next_offset_bytes"].clone();
    }
    assert_eq!(assembled, body);
    assert!(turn
        .history()
        .answer(&json!({"action":"read","seq":seq,"offset_bytes":1}))
        .unwrap_err()
        .contains("UTF-8 boundary"));
    let eof = turn.history().answer(&json!({"action":"read","seq":seq,"offset_bytes":body.len()})).unwrap();
    assert_eq!(eof["records"][0]["excerpt"], "");
    assert!(eof["records"][0]["next_offset_bytes"].is_null());
    let emoji =
        turn.history().answer(&json!({"action":"read","seq":seq,"offset_bytes":"İK".len(),"max_bytes":4})).unwrap();
    assert_eq!(emoji["records"][0]["excerpt"], "🪐");
}

#[tokio::test]
async fn history_mcp_missing_seq_only_suggests_readable_ids_in_this_session() {
    let (dir, turn) = fixture();
    let first = turn.event(ACTION, json!({"output":"first body"})).unwrap();
    let gap = turn.event("diagnostic.hint", json!({"output":"hidden diagnostic"})).unwrap();
    let last = turn.event("note.recorded", json!({"text":"last body"})).unwrap();
    let blob = turn.store.put_blob(b"hidden other body", "text/plain").unwrap();
    turn.store.write_with(move |tx, _| {
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES('other','session',?1)", [gap])?;
        tx.execute("INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            SELECT 'other',workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,1,1 FROM session WHERE id='s'", [])?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES('other-event','other',?1,'context.bridge_ledger',1,1,?2)", (gap, json!({"text":"hidden ledger"}).to_string()))?;
        // Even inconsistent projection metadata must not turn an unrelated event into a readable message.
        tx.execute("INSERT INTO message(id,session_id,role,finalized_seq,body_hash,skeletal_summary,complete,source_event_id)
            SELECT 'other-message','other','user',?1,?2,'',1,event_id FROM event WHERE stream_id='s' AND seq=?1", (gap, blob.blake3))?;
        Ok(())
    }).unwrap();
    let server = BridgeMcpServer::new();
    let token = server
        .register_session("s", dir.path().into(), Arc::new(harness_runtime::fake::FakeToolRunner::new()))
        .unwrap();
    server.set_bridge_window("s", Some(Arc::new(turn)));
    let invoke = |token: &str, catalog: &str, arguments: Value| {
        let mut headers = HeaderMap::new();
        headers.insert("x-harness-mcp-token", token.parse().unwrap());
        headers.insert("x-harness-mcp-catalog", catalog.parse().unwrap());
        handle_mcp_tool(
            State(server.inner.clone()),
            headers,
            Json(McpToolRequest { tool: "history".into(), arguments, call_id: None }),
        )
    };
    let args = json!({"action":"read","seq":gap,"max_bytes":64});
    let (status, Json(denied)) = invoke("not-registered", "catalog", args.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!denied.to_string().contains("[#"));
    let (status, Json(unpinned)) = invoke(&token, "wrong", args.clone()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!unpinned.to_string().contains("[#"));
    let (status, Json(miss)) = invoke(&token, "catalog", args).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(miss["is_error"], true);
    let message = miss["output"].as_str().unwrap();
    assert!(message.contains(&format!("[#{first}] {ACTION}")) && message.contains(&format!("[#{last}] note.recorded")));
    assert!(!message.contains("body") && !message.contains("diagnostic") && !message.contains("ledger"));
    let (_, Json(search)) = invoke(&token, "catalog", json!({"action":"search","query":"hidden"})).await;
    let empty: Value = serde_json::from_str(search["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(empty["records"], json!([]));
    assert!(empty["hint"].as_str().unwrap().contains("shorter"));
    let (_, Json(read)) = invoke(&token, "catalog", json!({"action":"read","seq":first,"max_bytes":64})).await;
    let page: Value = serde_json::from_str(read["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(page["records"][0]["excerpt"], json!({"output":"first body"}).to_string());
}

#[test]
fn history_page_schema_and_errors_do_not_fall_back_to_unbounded_reads() {
    let schema = definitions(false).into_iter().find(|tool| tool["name"] == "history").unwrap();
    let props = &schema["inputSchema"]["properties"];
    assert!(schema["description"].as_str().unwrap().contains("literal substring"));
    assert_eq!(props["max_bytes"]["maximum"], HISTORY_PAGE_BYTES);
    assert_eq!(props["offset_bytes"]["minimum"], 0);
    let (_dir, turn) = fixture();
    let seq = turn.event(ACTION, json!({"output":"a b c"})).unwrap();
    for args in [
        json!({"action":"read","seq":seq,"max_bytes":3}),
        json!({"action":"read","seq":seq,"max_bytes":HISTORY_PAGE_BYTES+1}),
        json!({"action":"read","seq":seq,"max_bytes":null}),
        json!({"action":"read","seq":seq,"max_bytes":"512"}),
        json!({"action":"read","seq":seq,"max_byte":512}),
        json!({"action":"read","seq":seq,"offset_bytes":-1}),
        json!({"action":"read","seq":seq,"offset_bytes":1.5}),
        json!({"action":"read","seq":seq,"offset_bytes":u64::MAX}),
        json!({"action":"read","seq":seq,"offset_bytes":null}),
        json!({"action":"read","seq":u64::MAX}),
        json!({"action":"search","query":"字".repeat(67)}),
    ] {
        assert!(turn.history().answer(&args).is_err(), "{args}");
    }
    // Strict-schema models send every declared field; the other action's fields are ignored.
    let filled = turn
        .history()
        .answer(&json!({"action":"read","seq":seq,"query":"","before_seq":seq+1,"max_bytes":4096,"offset_bytes":0}))
        .unwrap();
    assert_eq!(filled["records"][0]["seq"], seq);
    assert!(turn
        .history()
        .answer(&json!({"action":"search","query":"a b","seq":seq,"max_bytes":4,"offset_bytes":0}))
        .is_ok());
    let empty = turn.history().answer(&json!({"action":"search","query":"a.*c"})).unwrap();
    assert_eq!(empty["records"], json!([]));
    assert!(empty["hint"].as_str().unwrap().contains("shorter"));
}

#[tokio::test]
async fn review_history_read_reattaches_trusted_screenshot_blob() {
    let (_dir, turn) = fixture();
    let reg = review_registration();
    let bytes = b"fixture screenshot bytes";
    let blob = turn.store.put_blob(bytes, "image/png").unwrap();
    let mut tool = ToolExecResult::ok_readonly("captured");
    tool.images.push(harness_types::ToolImage {
        blob,
        path: "capture.png".into(),
        width: 100,
        height: 50,
        drawn: None,
    });
    let lines = turn.finish_tool("run_code", json!({}), &tool, false).await;
    let seq: u64 = lines[0].trim_start_matches("[#").trim_end_matches(']').parse().unwrap();
    let recalled = turn.execute(&reg, "history", json!({"action":"read","seq":seq})).await;
    assert!(!recalled.is_error);
    assert_eq!(recalled.images, tool.images);
    let content = crate::runtime_bridge::tool_images::mcp_content(Some(&turn.store), &recalled, true).unwrap();
    assert_eq!(content[1]["data"], harness_providers::encode_base64(bytes));
    let search = turn.execute(&reg, "history", json!({"action":"search","query":"captured"})).await;
    assert!(search.images.is_empty());
    let page = turn.execute(&reg, "history", json!({"action":"read","seq":seq,"max_bytes":64})).await;
    assert!(!page.is_error && page.images.is_empty());
}
