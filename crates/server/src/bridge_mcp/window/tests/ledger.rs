//! The entries of the ledger: what is kept, what is refused, and what the next window reads of them.

use super::*;

#[tokio::test]
async fn ledger_nudge_receipt_is_last_and_only_on_append() {
    let (_dir, turn) = fixture();
    append_ledger_fixture(&turn, 0, "current", "in_progress");
    append_ledger_fixture(&turn, 1, "other", "blocked");
    let result = ToolExecResult::ok_readonly(r#"{"recorded":true}"#);
    let input = json!({"task_id":"current"});
    let lines = turn.finish_tool("ledger_append", input.clone(), &result, false).await;
    let receipt = lines.last().unwrap();
    assert!(receipt.contains("other [blocked]") && !receipt.contains("current"));
    assert!(receipt.ends_with("已完成或已过时的请标 done/superseded。"));
    assert!(turn.finish_tool("ledger_read", input, &result, false).await.is_empty());
}

#[test]
fn ledger_latest_keeps_old_open_task_after_one_hundred_updates() {
    let (_dir, turn) = fixture();
    append_ledger_fixture(&turn, 0, "old-open", "in_progress");
    for id in 1..=100 {
        append_ledger_fixture(&turn, id, "frequently-updated", "in_progress");
    }
    let entries = turn.entries(None).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["revision"], 100);
    assert_eq!(entries[1]["task_id"], "old-open");

    let history = turn.entries(Some("frequently-updated")).unwrap();
    assert_eq!(history.len(), 25);
    assert_eq!(history[0]["revision"], 100);
    assert_eq!(history[24]["revision"], 76);
}

#[test]
fn ledger_latest_ranks_only_latest_state_and_keeps_the_existing_cap() {
    let (_dir, turn) = fixture();
    append_ledger_fixture(&turn, 0, "old-blocked", "blocked");
    append_ledger_fixture(&turn, 1, "old-open", "in_progress");
    append_ledger_fixture(&turn, 2, "finished", "in_progress");
    append_ledger_fixture(&turn, 3, "finished", "done");
    append_ledger_fixture(&turn, 4, "replaced", "blocked");
    append_ledger_fixture(&turn, 5, "replaced", "superseded");
    for id in 6..=30 {
        append_ledger_fixture(&turn, id, &format!("recent-{id}"), "done");
    }
    let entries = turn.entries(None).unwrap();
    assert_eq!(entries.len(), 25);
    assert_eq!(entries[0]["task_id"], "old-open");
    assert_eq!(entries[1]["task_id"], "old-blocked");
    assert_eq!(entries[2]["revision"], 30);
    assert_eq!(entries[24]["revision"], 8);
    assert!(!entries.iter().any(|entry| matches!(entry["task_id"].as_str(), Some("finished" | "replaced"))));
    assert_eq!(turn.entries(Some("finished")).unwrap()[0]["status"], "done");
    assert_eq!(turn.entries(Some("replaced")).unwrap()[0]["status"], "superseded");
}

#[test]
fn ledger_schema_advertises_the_validator_utf8_byte_boundaries() {
    let schema = definitions().into_iter().find(|tool| tool["name"] == "ledger_append").unwrap();
    let props = &schema["inputSchema"]["properties"];
    let valid = json!({
        "task_id": "t", "title": "Work", "status": "in_progress", "text": "progress",
        "next_step": "verify", "work_style": "Inspect independent files together.", "standing": "Run lint.", "anchors": [{"path": "f", "text": "target"}]
    });
    for (property, field, limit) in [
        ("/task_id", "/task_id", 100),
        ("/title", "/title", 240),
        ("/text", "/text", 1800),
        ("/next_step", "/next_step", 1200),
        ("/work_style", "/work_style", NEXT_STEP_MAX_BYTES),
        ("/standing", "/standing", STANDING_MAX_BYTES),
        ("/anchors/items/properties/path", "/anchors/0/path", 350),
        ("/anchors/items/properties/text", "/anchors/0/text", 600),
    ] {
        let spec = props.pointer(property).unwrap();
        assert!(spec["description"].as_str().unwrap().contains(&format!("{limit} UTF-8 bytes")));
        assert!(spec.get("maxLength").is_none());
        let mut value = valid.clone();
        let mut at_limit = "字".repeat(limit / 3) + &"a".repeat(limit % 3);
        *value.pointer_mut(field).unwrap() = json!(at_limit);
        serde_json::from_value::<Entry>(value.clone()).unwrap().validate().unwrap();
        at_limit.push('a');
        *value.pointer_mut(field).unwrap() = json!(at_limit);
        let err = serde_json::from_value::<Entry>(value).unwrap().validate().unwrap_err();
        assert!(err.contains(&format!("{} UTF-8 bytes; maximum is {limit} bytes", limit + 1)));
        assert_eq!(err.contains(STANDING_FULL_HINT), property == "/standing");
    }
}

#[tokio::test]
async fn native_window_standalone_agy_child_persists_and_rebuilds_ledger() {
    let (dir, fixture) = fixture();
    let server = BridgeMcpServer::new();
    let token = server
        .register_session("s", dir.path().into(), Arc::new(harness_runtime::fake::FakeToolRunner::new()))
        .unwrap();
    server.update_access("s", |access| access.is_subagent = true);
    let base = server.pin_tools("s", &json!({"tools":[]})).unwrap();
    let (catalog, _) = server.pin_window_tools("s", &base, WindowMode::BetweenTurns, false).unwrap();
    let window = Arc::new(WindowTurn::automatic(
        catalog.id.clone(),
        "s".into(),
        "r".into(),
        fixture.store.clone(),
        fixture.dispatcher.clone(),
        Some(100),
    ));
    assert!(catalog.tools.iter().any(|t| t["name"] == "ledger_append" && t["inputSchema"].is_object()));
    server.set_bridge_window("s", Some(window.clone()));
    assert!(server.idle_claude_window("s").is_none());
    let mut headers = HeaderMap::new();
    headers.insert("x-harness-mcp-token", token.parse().unwrap());
    headers.insert("x-harness-mcp-catalog", catalog.id.parse().unwrap());
    let (status, Json(result)) = handle_mcp_tool(
        State(server.inner.clone()),
        headers,
        Json(McpToolRequest {
            tool: "ledger_append".into(),
            call_id: None,
            arguments: json!({
                "task_id":"agy", "title":"Investigate", "status":"in_progress", "text":"located", "next_step":"AGY_NEXT"
            }),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["is_error"], false, "{result}");
    let prompt = window.child_resume_prompt("Continue", "Earlier").unwrap().unwrap();
    assert!(prompt.contains("Task ledger (latest per task)") && prompt.contains("AGY_NEXT"));
}

#[test]
fn handoff_budget_protects_open_tasks_and_decisions() {
    let mut entries = (0..25).map(|i| json!({"status":"done","task_id":i,"text":"旧".repeat(600)})).collect::<Vec<_>>();
    let active =
        json!({"task_id":"current","status":"in_progress","next_step":"verify","anchors":[{"path":"a","text":"b"}]});
    let decision = json!({"task_id":"chosen","status":"done","text":"Decision: keep local"});
    entries.extend([active.clone(), decision.clone()]);
    let ledger = budgeted_ledger(entries);
    assert!(ledger.len() <= LEDGER_BYTES);
    let saved: Vec<Value> = serde_json::from_str(&ledger).unwrap();
    assert!(saved.contains(&active) && saved.contains(&decision));
    let large = "中文".repeat(5000);
    let cut = continuation_request(&large, Some(42));
    assert!(cut.len() < 2300 && cut.contains("seq:42"));
    let whole = "Do every ticket until none is left. ".repeat(60);
    assert_eq!(continuation_request(&whole, Some(42)), whole);
    assert!(cheaper_to_rebuild(100_000, "short"));
    assert!(!cheaper_to_rebuild(100_000, &large));
}

#[tokio::test]
async fn child_ledger_only_advances_on_changes_and_stall_survives_a_native_change() {
    let (_dir, mut turn) = fixture();
    turn.rollover_budget = Some(12);
    let entry = |status: &str, next_step: &str, text: &str| {
        serde_json::from_value::<Entry>(
            json!({"task_id":"task","title":"Test","status":status,"text":text,"next_step":next_step}),
        )
        .unwrap()
    };
    assert!(turn.advances_ledger(&entry("in_progress", "read", "first")).unwrap(), "new task");
    record_auto_ledger(&turn, "bridge-ledger-a", "in_progress", "read");
    // 只换措辞不算进展 / Rewording alone is not progress.
    assert!(!turn.advances_ledger(&entry("in_progress", "read", "reworded")).unwrap());
    assert!(turn.advances_ledger(&entry("in_progress", "edit", "first")).unwrap(), "next_step");
    assert!(turn.advances_ledger(&entry("done", "read", "first")).unwrap(), "status");
    turn.state.lock().await.window.stalled = 1;
    turn.observe(&json!({"native":"other","request":"r","tokens":50})).await.unwrap();
    assert_eq!(turn.state.lock().await.window.stalled, 1);
}

#[tokio::test]
async fn standing_is_sticky_replaced_only_by_the_model_and_flags_dropped_items() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    let entry = |extra: Value| {
        let mut v = json!({"task_id":"task", "title":"Work", "status":"in_progress", "text":"Ready", "next_step":"Verify changes"});
        if let Some(s) = extra.as_str() {
            v["standing"] = json!(s);
        }
        v
    };
    let first = turn
        .execute_tool(
            &reg,
            "ledger_append",
            entry(json!("- run lint at every milestone\n- constraints are in CONSTRAINTS.md")),
        )
        .await
        .unwrap();
    assert!(first.get("standing_removed").is_none());
    let second = turn.execute_tool(&reg, "ledger_append", entry(Value::Null)).await.unwrap();
    assert!(second.get("standing_removed").is_none());
    let latest = turn.entries(Some("task")).unwrap();
    assert_eq!(latest[0]["standing"], "- run lint at every milestone\n- constraints are in CONSTRAINTS.md");
    let third = turn
        .execute_tool(
            &reg,
            "ledger_append",
            entry(json!("1. constraints are in CONSTRAINTS.md\n2. run tests before commit")),
        )
        .await
        .unwrap();
    assert_eq!(third["standing_removed"], json!(["run lint at every milestone"]));
    assert!(third["standing_note"].as_str().unwrap().contains("rewrite standing"));
    let latest = turn.entries(Some("task")).unwrap();
    assert_eq!(latest[0]["standing"], "1. constraints are in CONSTRAINTS.md\n2. run tests before commit");
    turn.execute_tool(&reg, "ledger_append", entry(Value::Null)).await.unwrap();
    assert_eq!(
        turn.entries(Some("task")).unwrap()[0]["standing"],
        "1. constraints are in CONSTRAINTS.md\n2. run tests before commit"
    );
    finish.await;
}

#[tokio::test]
async fn checkpoint_can_add_lines_and_omitted_notes_are_kept() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    let base = json!({"task_id":"task", "title":"Work", "status":"in_progress", "next_step":"Verify"});
    let entry = |extra: Value| {
        let mut v = base.clone();
        v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        v
    };
    let latest = || turn.entries(Some("task")).unwrap()[0].clone();
    turn.execute_tool(
        &reg,
        "ledger_append",
        entry(json!({"text":"A done", "work_style":"batch reads", "standing":"- run lint"})),
    )
    .await
    .unwrap();
    let added = turn
        .execute_tool(
            &reg,
            "ledger_append",
            entry(json!({"text":"A done\nB done", "standing":"- run tests", "add":true})),
        )
        .await
        .unwrap();
    assert!(added.get("standing_removed").is_none());
    assert_eq!(added["stored_bytes"]["text"], format!("13/{TEXT_MAX_BYTES}"));
    let now = latest();
    assert_eq!(
        (&now["text"], &now["work_style"], &now["standing"]),
        (&json!("A done\nB done"), &json!("batch reads"), &json!("- run lint\n- run tests"))
    );
    assert!(now.get("add").is_none());
    let err = turn
        .execute_tool(&reg, "ledger_append", entry(json!({"text":"x".repeat(TEXT_MAX_BYTES), "add":true})))
        .await
        .unwrap_err();
    assert!(err.contains("Nothing was saved") && err.contains("without add"), "{err}");
    turn.execute_tool(&reg, "ledger_append", entry(json!({"text":"Decision: use B", "add":true}))).await.unwrap();
    assert_eq!(latest()["text"], "Decision: use B");
    turn.execute_tool(&reg, "ledger_append", entry(json!({"text":"All condensed"}))).await.unwrap();
    assert_eq!((&latest()["text"], &latest()["work_style"]), (&json!("All condensed"), &json!("batch reads")));
    finish.await;
}

#[tokio::test]
async fn handoff_shows_standing_verbatim_before_next_step_and_omits_it_when_absent() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    for with in [true, false] {
        let (_dir, mut turn, reg, finish) = active_window_fixture().await;
        turn.limit = 256_000;
        turn.observe(&json!({"native":"old","request":"m","tokens":100_000})).await.unwrap();
        let mut entry = json!({"task_id":"task", "title":"Work", "status":"in_progress", "text":"Ready", "next_step":"Verify changes"});
        if with {
            entry["standing"] = json!("ALWAYS run cargo clippy before each commit");
        }
        turn.execute_tool(&reg, "ledger_append", entry).await.unwrap();
        let plan = turn.prepare(&reg, &json!({"native":"old"})).await.unwrap();
        let prompt = plan["prompt"].as_str().unwrap();
        if with {
            let at = prompt.find("ALWAYS run cargo clippy before each commit").unwrap();
            assert!(prompt.contains("Standing requirements you wrote earlier"));
            assert!(prompt.contains("except any that a later instruction or assigned work item explicitly replaced"));
            assert!(prompt.contains("the newer version applies from then on"));
            assert!(at < prompt.rfind("Verify changes").unwrap());
            assert!(at < prompt.find("Current disk anchors").unwrap());
            assert!(at < prompt.find("Task ledger (latest per task)").unwrap());
        } else {
            assert!(!prompt.contains("Standing requirements"));
        }
        finish.await;
    }
}

#[test]
fn standing_block_is_counted_in_first_request_metrics() {
    let (prompt, metrics) = prepare_prompt_with_standing(["request", "tower", "[]", "", "[]"], "keep X", None, 0);
    assert!(prompt.contains("keep X"));
    assert_eq!(metrics.unwrap().text_utf8_bytes, prompt.len() as u64);
}

#[test]
fn handoff_carries_latest_work_style_in_ledger_and_keeps_legacy_entries_valid() {
    let (_dir, turn) = fixture();
    let sid = SessionId::new("s");
    let mut value = json!({"task_id":"a","title":"Check configuration","status":"in_progress","text":"Located files","next_step":"Review settings"});
    let legacy: Entry = serde_json::from_value(value.clone()).unwrap();
    legacy.validate().unwrap();
    assert!(serde_json::to_value(legacy).unwrap().get("work_style").is_none());
    for (id, style) in [
        ("old", "Read each config separately"),
        ("new", "Inspect independent files together; apply dependent changes in order."),
    ] {
        value["work_style"] = json!(style);
        let entry: Entry = serde_json::from_value(value.clone()).unwrap();
        entry.validate().unwrap();
        harness_runtime::rewind::execute_store_record_note(
            &turn.store,
            &sid,
            &LedgerNoteEntry {
                id: format!("bridge-ledger-{id}"),
                kind: "progress".into(),
                task_key: Some("a".into()),
                status: Some("active".into()),
                content: serde_json::to_string(&entry).unwrap(),
                evidence_seq: None,
                is_pinned: false,
            },
        )
        .unwrap();
    }
    let entries = turn.entries(None).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["work_style"], value["work_style"]);
    let ledger = serde_json::to_string(&entries).unwrap();
    let (prompt, metrics) = prepare_prompt(["request", "tower", &ledger, "anchors", "actions"], None, 0);
    assert!(prompt.contains(value["work_style"].as_str().unwrap()));
    assert!(!prompt.contains("Read each config separately"));
    assert!(prompt.contains("where it still fits the task and the user's instructions"));
    assert_eq!(metrics.unwrap().text_utf8_bytes, prompt.len() as u64);
}

#[test]
fn handoff_tower_keeps_each_repeated_body_once() {
    let brief = "Project brief: build the renderer and keep every acceptance check green for review";
    let detail = "Second brief line: only touch the puddle files and report which checks stayed unmet";
    let note = "12:06 reviewed the props pass, type check is clean and the sign fit test passes";
    let tower = format!("[L3.1]\n- 📌 [PIN:message @#2] user #2: {brief}\n{detail}\n- [note:progress task=a] {note}\n- 📌 [MSG #2] {brief}\n{detail}\n[L3.3]\n[#2 USER 📌PIN] {brief}\n{detail}\n- 事务笔记 (<note:progress task=a>): {note}\nshort\nshort");
    let out = dedupe_tower(&tower);
    for body in [brief, detail, note] {
        assert_eq!(out.matches(body).count(), 1, "{out}");
    }
    assert!(
        out.contains("[#2 USER 📌PIN] （正文见前文）") && out.contains("[L3.3]") && out.ends_with("short\nshort"),
        "{out}"
    );
}

#[tokio::test]
async fn opt_in_progress_excerpt_is_bounded_deduplicated_and_never_replayed() {
    let (_dir, turn) = fixture();
    let status = "已通过".repeat(500);
    let seq = turn
        .event(
            ACTION,
            json!({"name":"run_code","input":{"code":"ignored input"},"output":status,
        "is_error":false,"mutated":false}),
        )
        .unwrap();
    let recent = turn.recent_actions(&turn.run, Some(seq)).unwrap();
    assert_eq!(recent.as_array().unwrap().len(), 1);
    assert_eq!(recent[0]["recorded_progress_excerpt"], true);
    assert!(turn.progress_snapshot("another-run", seq).unwrap().is_none());
    assert!(turn.progress_snapshot(&turn.run, u64::MAX).unwrap().is_none());
    for n in 1..=8 {
        turn.event(
            ACTION,
            json!({"name":"read","input":{},"output":format!("read {n}"),"is_error":false,"mutated":false}),
        )
        .unwrap();
    }
    let ordinary = turn.recent_actions(&turn.run, None).unwrap();
    assert_eq!(ordinary.as_array().unwrap().len(), 8);
    assert!(!ordinary.to_string().contains("已通过"));
    let expanded = turn.recent_actions(&turn.run, Some(seq)).unwrap();
    assert_eq!(expanded.as_array().unwrap().len(), 9);
    assert_eq!(expanded[0]["seq"], seq);
    assert_eq!(expanded[0]["result"].as_str().unwrap().chars().count(), 640);
    assert!(!expanded.to_string().contains("ignored input"));
    let failed = turn.event(ACTION, json!({"name":"read","output":"error","is_error":true,"mutated":false})).unwrap();
    assert!(turn.progress_snapshot(&turn.run, failed).unwrap().is_none());
    let write =
        turn.event(ACTION, json!({"name":"run_code","output":"saved","is_error":false,"mutated":true})).unwrap();
    assert!(turn.progress_snapshot(&turn.run, write).unwrap().is_none());
    assert!(turn.progress_snapshot(&turn.run, seq).unwrap().is_none());
    assert_eq!(turn.recent_actions(&turn.run, Some(seq)).unwrap().as_array().unwrap().len(), 8);
}
