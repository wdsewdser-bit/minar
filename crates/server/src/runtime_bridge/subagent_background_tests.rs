use super::*;

async fn wait_for<T>(mut ready: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Some(result) = ready() { return result; }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }).await.expect("subagent test condition did not become ready")
}

async fn send(f: &Fixture, sid: &str, id: &str) {
    f.service.turn_send(&f.admin, command(id, json!({
        "session_id": sid, "skip_prefetch": true,
        "content": [{"type":"text", "text":"Work independently"}]
    }))).await.unwrap();
}

fn has_tool_result(request: &PreparedRequest, id: &str, expected: &str, is_error: bool) -> bool {
    request.messages.iter().flat_map(|m| &m.blocks).any(|block| {
        matches!(block, Block::ToolResult { call_id, content, is_error: error, .. }
            if call_id.as_str() == id && content.contains(expected) && *error == is_error)
    })
}

fn notice(f: &Fixture, parent: &str, status: &str) -> Option<Value> {
    f.events(parent, "input.enqueued").into_iter().find(|e| e["notification"]["status"] == status)
}

#[tokio::test]
async fn background_subagents_return_before_children_and_wake_parent_with_results() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let release = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(release.clone(), vec![
        ModelEvent::TextDelta { text: "BACKGROUND_EVIDENCE_42".into() }
    ]));
    provider.high_scripts.lock().unwrap().push_back(ScriptAction::Wait(Arc::new(tokio::sync::Notify::new()), vec![]));
    provider.push_low(tool_call_events("bg-one", "subagent", json!({"brief":"first", "context":"fresh"})));
    provider.push_low(tool_call_events("bg-two", "subagent", json!({"brief":"second", "context":"fresh", "tier":"high", "background":true})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_CONTINUED".into() }]);
    send(&f, &sid, "bg-turn").await;
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_CONTINUED");
    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 2);
    assert!(started.iter().all(|item| item["background"] == true));
    let one = started[0]["child_id"].as_str().unwrap();
    let two = started[1]["child_id"].as_str().unwrap();
    assert_ne!(one, two);
    assert_eq!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"].as_array().unwrap()
        .iter().filter(|item| item["state"] == "running").count(), 2);
    assert!(f.events(&sid, "subagent.completed").is_empty());
    let requests = provider.take_requests();
    assert!(requests.iter().any(|r| has_tool_result(r, "bg-one", &format!("[subagent_id: {one}]"), false)));
    assert!(requests.iter().any(|r| has_tool_result(r, "bg-two", &format!("[subagent_id: {two}]"), false)));

    provider.push_low(tool_call_events("busy-resume", "subagent", json!({"resume":one, "brief":"too early"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_RESUME_REJECTED".into() }]);
    send(&f, &sid, "bg-busy-resume-turn").await;
    wait_for(|| (f.events(&sid, "run.finished").len() == 2).then_some(())).await;
    assert!(provider.take_requests().iter().any(|r| has_tool_result(r, "busy-resume", "SUBAGENT_STILL_RUNNING", true)));

    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_WOKE".into() }]);
    release.notify_one();
    wait_for(|| (f.events(&sid, "run.finished").len() == 3).then_some(())).await;
    let card = notice(&f, &sid, "succeeded").unwrap();
    assert_eq!(card["notification"]["job_id"], one);
    assert!(f.service.store.get_job_notification(card["notification"]["id"].as_str().unwrap()).unwrap().unwrap().delivered_at.is_some());
    assert!(provider.take_requests().iter().filter(|r| r.session_id.as_str() == sid)
        .any(|r| r.messages.iter().flat_map(|m| &m.blocks).any(|b| {
            matches!(b, Block::Text { text } if text.contains("<result>BACKGROUND_EVIDENCE_42") && text.contains(one))
        })));
    assert_eq!(f.service.session_stop_subagent(json!({"session_id":sid,"subagent_id":two})).unwrap()["status"], "requested");
    wait_for(|| f.events(&sid, "subagent.failed").into_iter().find(|e| e["child_id"] == two && e["state"] == "cancelled")).await;
    f.shutdown().await;
}

#[tokio::test]
async fn background_subagent_restart_marks_failure_and_same_id_is_resumable() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_med_hang(Arc::new(AtomicBool::new(false)));
    provider.push_low(tool_call_events("lost-bg", "subagent", json!({"brief":"interrupted task", "context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_BEFORE_RESTART".into() }]);
    send(&f, &sid, "before-restart").await;
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_BEFORE_RESTART");
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    wait_for(|| (!f.events(&child, "run.started").is_empty()).then_some(())).await;
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());

    // Reopen the same durable state without gracefully settling the old child.
    let registry = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
    registry.register(f.service.registry.get_provider("tiered").unwrap());
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_GOT_RESTART_NOTICE".into() }]);
    let restarted = RuntimeService::new(f.service.store.clone(), f.service.dispatcher.clone(), registry,
        f.service.default_bindings.lock().unwrap().clone()).unwrap();
    wait_for(|| (f.events(&sid, "run.finished").len() == 2).then_some(())).await;
    let card = notice(&f, &sid, "interrupted").unwrap();
    assert_eq!(card["notification"]["job_id"], child);
    assert!(f.service.store.get_job_notification(card["notification"]["id"].as_str().unwrap()).unwrap().unwrap().delivered_at.is_some());
    assert_eq!(restarted.session_subagents(json!({"session_id":sid})).unwrap()["items"][0]["state"], "interrupted");
    // Retire the now-obsolete in-memory task before running the resumed child.
    f.service.registry.cancel_subagents(Some(&sid), None).await;
    provider.push_med(vec![ModelEvent::TextDelta { text: "RESUMED_RESULT".into() }]);
    provider.push_low(tool_call_events("resume-interrupted", "subagent", json!({"resume":child,"brief":"continue"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "PARENT_CONTINUED_AFTER_RESTART".into() }]);
    restarted.turn_send(&f.admin, command("resume-after-restart", json!({"session_id":sid, "skip_prefetch":true,
        "content":[{"type":"text","text":"resume after restart"}]}))).await.unwrap();
    let second = wait_for(|| notice(&f, &sid, "succeeded")).await;
    assert_eq!(second["notification"]["job_id"], child);
    assert!(second["notification"]["output"].as_str().unwrap().contains("RESUMED_RESULT"));
    assert_eq!(f.events(&sid, "subagent.failed").iter().filter(|e| e["child_id"] == child).count(), 1);
    restarted.shutdown().await;
    f.shutdown().await;
}

#[tokio::test]
async fn background_subagent_permission_survives_parent_stop_and_rewind_withdraws_result() {
    let (f, provider, sid) = setup_tiered_fixture("ask").await;
    provider.push_low(vec![ModelEvent::TextDelta { text: "rewind anchor".into() }]);
    send(&f, &sid, "bg-rewind-anchor").await;
    assert_eq!(f.finalized(&sid).await["text"], "rewind anchor");
    let handle = f.service.ensure_session(&sid).unwrap();
    let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    provider.push_med(tool_call_events("bg-write", "write", json!({"path":"bg-approval.txt","content":"approved"})));
    provider.push_med_hang(Arc::new(AtomicBool::new(false)));
    provider.push_low(tool_call_events("request-background", "subagent", json!({"brief":"needs approval","context":"fresh"})));
    provider.low_scripts.lock().unwrap().push_back(ScriptAction::Wait(Arc::new(tokio::sync::Notify::new()), vec![]));
    send(&f, &sid, "bg-parent-stopped").await;
    let permission = wait_for(|| f.events(&sid, "permission.requested").into_iter().next()).await;
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    assert_eq!(permission["background_child_id"], child);
    let run = f.events(&sid, "run.started").last().unwrap()["run_id"].clone();
    f.service.turn_interrupt(&f.admin, command("bg-stop-parent", json!({"session_id":sid,"run_id":run}))).await.unwrap();
    wait_for(|| (f.events(&sid, "run.finished").len() == 2).then_some(())).await;
    assert!(f.events(&sid, "permission.resolved").is_empty());
    assert_eq!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0]["state"], "running");
    f.service.permission_reply(&f.admin, command("bg-approve", json!({"permission_id":permission["permission_id"],"decision":"once"}))).unwrap();
    wait_for(|| f._dir.path().join("data/workspaces/isolated/bg-approval.txt").exists().then_some(())).await;

    f.service.session_context_mutate(&f.admin, "session.revert", command("bg-rewind", json!({
        "session_id":sid, "expected_seq":f.seq(&sid), "target_checkpoint_id":checkpoint, "mode":"context_only"
    }))).await.unwrap();
    assert_eq!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0]["state"], "cancelled");
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert!(notice(&f, &sid, "cancelled").is_none());
    f.shutdown().await;
}

#[tokio::test]
async fn files_only_restores_running_child_writes_and_keeps_its_notification() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(vec![ModelEvent::TextDelta { text: "file anchor".into() }]);
    send(&f, &sid, "file-anchor").await;
    f.finalized(&sid).await;
    let handle = f.service.ensure_session(&sid).unwrap();
    let checkpoint = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    provider.push_low(tool_call_events("bg-writer", "subagent", json!({"brief":"create file","context":"fresh"})));
    provider.push_low(tool_call_events("bg-reader", "subagent", json!({"brief":"investigate","context":"fresh","allow_write":false,"tier":"high"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "parent done".into() }]);
    let release = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(release.clone(),
        tool_call_events("child-create", "write", json!({"path":"bg-created.txt","content":"temporary"}))));
    let reader_cancelled = Arc::new(AtomicBool::new(false));
    let reader_started = Arc::new(AtomicBool::new(false));
    provider.high_scripts.lock().unwrap().push_back(ScriptAction::Hang { cancelled: reader_cancelled.clone(), started: Some(reader_started.clone()) });
    let cancelled = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Hang { cancelled: cancelled.clone(), started: Some(started.clone()) });
    send(&f, &sid, "write-bg-turn").await;
    wait_for(|| (reader_started.load(Ordering::SeqCst) && f.events(&sid,"run.finished").len()==2).then_some(())).await;
    let noop = f.service.session_context_mutate(&f.admin,"session.revert",command("files-only-noop",json!({
        "session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":checkpoint,"mode":"files_only"
    }))).await.unwrap_err();
    assert_eq!(noop.message,"NOTHING_TO_REVERT");
    assert!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"].as_array().unwrap()
        .iter().filter(|item| item["state"]=="running").count()==2);
    release.notify_one();
    wait_for(|| started.load(Ordering::SeqCst).then_some(())).await;
    let disk = f._dir.path().join("data/workspaces/isolated/bg-created.txt");
    assert_eq!(std::fs::read_to_string(&disk).unwrap(), "temporary");
    let child = f.events(&sid,"subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    assert!(!f.events(&child,"file.change").is_empty());
    let reverted = f.service.session_context_mutate(&f.admin,"session.revert",command("files-only-bg",json!({
        "session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":checkpoint,"mode":"files_only"
    }))).await.unwrap();
    assert!(!disk.exists(), "file was not restored: {reverted}");
    assert!(cancelled.load(Ordering::SeqCst));
    assert!(!reader_cancelled.load(Ordering::SeqCst));
    assert!(f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"].as_array().unwrap()
        .iter().any(|item| item["readonly"]==true && item["state"]=="running"));
    let card = wait_for(|| notice(&f,&sid,"cancelled")).await;
    assert_eq!(card["notification"]["job_id"], child);
    let row = f.service.store.get_job_notification(card["notification"]["id"].as_str().unwrap()).unwrap().unwrap();
    assert_ne!(serde_json::from_str::<Value>(&row.payload).unwrap()["withdrawn"], true);
    assert!(f.events(&sid,"context.activated").iter().all(|e| e["reason"]!="revert"));
    f.shutdown().await;
}

#[tokio::test]
async fn both_reverts_sync_child_files_without_overwriting_external_changes() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(vec![ModelEvent::TextDelta { text: "before child".into() }]);
    send(&f,&sid,"sync-anchor").await;
    f.finalized(&sid).await;
    let checkpoint = f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    provider.push_low(tool_call_events("sync-writer", "subagent", json!({"background":false,"brief":"write two files","context":"fresh"})));
    provider.push_low(vec![ModelEvent::TextDelta { text: "sync parent done".into() }]);
    for file in ["child-clean.txt","child-conflict.txt"] {
        provider.push_med(tool_call_events(file,"write",json!({"path":file,"content":"owned"})));
    }
    provider.push_med(vec![ModelEvent::TextDelta { text: "child written".into() }]);
    send(&f,&sid,"sync-write").await;
    wait_for(|| (f.events(&sid,"run.finished").len()==2).then_some(())).await;
    let ws = f._dir.path().join("data/workspaces/isolated");
    assert_eq!(std::fs::read_to_string(ws.join("child-clean.txt")).unwrap(),"owned");
    std::fs::write(ws.join("child-conflict.txt"),"external").unwrap();
    let reverted = f.service.session_context_mutate(&f.admin,"session.revert",command("both-sync",json!({
        "session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":checkpoint,"mode":"both"
    }))).await.unwrap();
    assert!(!ws.join("child-clean.txt").exists(), "{reverted}");
    assert_eq!(std::fs::read_to_string(ws.join("child-conflict.txt")).unwrap(),"external");
    assert_eq!(reverted["file_report"]["conflicts"][0]["path_display"],"child-conflict.txt", "{reverted}");
    assert!(f.events(&sid,"context.activated").iter().any(|e| e["reason"]=="revert"));
    f.shutdown().await;
}

#[tokio::test]
async fn queued_dispatch_uses_invocation_origin_even_before_its_run_row_exists() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let shared = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let registry = &f.service.registry;
    let seed = |rid: &str| append_internal_event(&f.service.dispatcher,&sid,"run.started",Some(rid),
        json!({"run_id":rid,"tier":"low","backend":"tiered","model":"model-low","thinking":"off"}),None,auth::now_ms()).unwrap();
    let old = "older-visible-run";
    seed(old);
    let native = RunId::new("actual-native-run");
    let wake = Arc::new(tokio::sync::Notify::new());
    for _ in 0..2 { provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(wake.clone(), vec![])); }
    let input = json!({"brief":"check invocation origin","context":"fresh"});
    let result = shared.execute_in_turn(&native,CallId::new("queued-native"),"subagent".into(),input.clone(),CancellationToken::new()).await;
    assert!(!result.is_error,"{}",result.output);
    let bridge = "actual-bridge-run";
    let mcp = registry.agy_mcp();
    mcp.set_bridge_turn(&sid,bridge.into(),&CancellationToken::new(),CancellationToken::new());
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (endpoint,token,_) = mcp.session_env(&sid).unwrap();
    let addr = endpoint.trim_start_matches("http://").trim_end_matches("/mcp/tool");
    let body = json!({"tool":"subagent","arguments":input}).to_string();
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(format!("POST /mcp/tool HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nX-Harness-Mcp-Token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let response: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(response["ok"],true,"{response}");
    let origins = f.service.store.read_with(|c| {
        let mut q = c.prepare("SELECT json_extract(spec_json,'$.origin_run_id'),parent_run_id FROM job WHERE session_id=?1 AND kind='subagent' ORDER BY rowid")?;
        let rows = q.query_map([&sid], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?;
        Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
    }).unwrap();
    assert_eq!(origins,vec![(native.to_string(),None),(bridge.to_owned(),None)]);
    append_internal_event(&f.service.dispatcher,&sid,"run.finished",Some(old),json!({"run_id":old,"status":"succeeded"}),None,auth::now_ms()).unwrap();
    seed(native.as_str());
    assert!(f.service.store.read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM job WHERE session_id=?1 AND parent_run_id=?2",(&sid,native.as_str()),|r|r.get::<_,u64>(0))?)).unwrap()==1);
    f.shutdown().await;
}
