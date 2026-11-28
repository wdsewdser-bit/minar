use super::*;
use harness_runtime::{
    ContextAssemblyConfig, TowerEngine, reconstruct_session_context_from_events,
};
use harness_types::{SessionId, features::HarnessFeatures};

fn fixture() -> (tempfile::TempDir, WindowTurn) {
    let dir = tempfile::tempdir().unwrap();
    let mut config = harness_store::StoreConfig::new(dir.path());
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(config).unwrap();
    store.write_with(|tx,_| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
            INSERT INTO stream(id,kind) VALUES('s','session');
            INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            VALUES('s','w','Window test','claude-bridge','claude-haiku-5-5','{}','{}','{}','running',1,1);")?;
        Ok(())
    }).unwrap();
    let dispatcher = Dispatcher::new(store.clone()).unwrap();
    let mut turn = WindowTurn::new(
        "catalog".into(),
        "s".into(),
        "r".into(),
        "claude-bridge".into(),
        store,
        dispatcher,
        Some(100),
    )
    .unwrap();
    turn.limit = 100;
    turn.thresholds = ContextThresholds::default();
    turn.cooldown = 30;
    turn.hourly = 4;
    (dir, turn)
}

#[tokio::test]
async fn reminders_are_live_per_native_window_and_replayed_without_duplicates() {
    let (_dir, turn) = fixture();
    let ok = ToolExecResult::ok_readonly("marker");
    turn.observe(&json!({"native":"old","request":"m1","tokens":50}))
        .await
        .unwrap();
    let first = turn
        .finish_tool("run_code", json!({"code":"marker"}), &ok, false)
        .await;
    assert_eq!(first.len(), 2);
    assert!(first[1].contains("Context hint"));
    turn.observe(&json!({"native":"old","request":"m1","tokens":50}))
        .await
        .unwrap();
    assert_eq!(turn.state.lock().await.window.requests, 1);
    turn.observe(&json!({"native":"old","request":"m2","tokens":75}))
        .await
        .unwrap();
    let second = turn.finish_tool("run_code", json!({}), &ok, false).await;
    assert_eq!(second.len(), 2);
    assert!(second[1].contains("Context urge"));
    let mut reopened = WindowTurn::new(
        turn.catalog.clone(),
        turn.session.clone(),
        "r2".into(),
        turn.backend.clone(),
        turn.store.clone(),
        turn.dispatcher.clone(),
        Some(100),
    )
    .unwrap();
    reopened.limit = 100;
    reopened.thresholds = ContextThresholds::default();
    assert_eq!(
        reopened
            .finish_tool("context", json!({}), &ok, false)
            .await
            .len(),
        0
    );
    reopened
        .observe(&json!({"native":"fresh","request":"m3","tokens":90}))
        .await
        .unwrap();
    assert_eq!(
        reopened
            .finish_tool("context", json!({}), &ok, false)
            .await
            .len(),
        3
    );
}

#[tokio::test]
async fn history_evidence_and_freshness_use_durable_session_numbers() {
    let (_dir, turn) = fixture();
    let entry = |status: &str, next_step: &str, evidence: Vec<u64>| Entry {
        task_id: "a".into(),
        title: "Test".into(),
        status: status.into(),
        text: "Read source".into(),
        next_step: next_step.into(),
        anchors: vec![],
        evidence,
    };
    assert!(entry("in_progress", "", vec![]).validate().is_err());
    assert!(entry("done", "", vec![]).validate().is_err());
    assert!(entry("in_progress", "verify", vec![]).validate().is_ok());
    let mut window = Window {
        native: "old".into(),
        ..Window::default()
    };
    assert!(turn.voluntary(&window).unwrap().unwrap().contains("stale"));
    let seq=turn.event(ACTION,json!({"name":"run_code","input":{"code":"some code"},"output":"exact original","is_error":false})).unwrap();
    assert!(turn.successful_evidence(seq).unwrap());
    assert!(!turn.successful_evidence(seq + 1).unwrap());
    let failed = turn.event(ACTION, json!({"is_error":true})).unwrap();
    assert!(!turn.successful_evidence(failed).unwrap());
    let value = turn.history(&json!({"action":"read","seq":seq})).unwrap();
    assert_eq!(value["records"][0]["original"]["output"], "exact original");
    assert_eq!(
        turn.history(&json!({"action":"search","query":"EXACT"}))
            .unwrap()["records"][0]["seq"],
        seq
    );
    turn.event("context.bridge_ledger", json!({"native":"old"}))
        .unwrap();
    assert!(turn.fresh("old").unwrap());
    assert!(!turn.fresh("fresh").unwrap());
    turn.event(SWITCH, json!({"new_native_session":"old"}))
        .unwrap();
    assert!(
        turn.voluntary(&window)
            .unwrap()
            .unwrap()
            .contains("cooldown")
    );
    window.requests = 30;
    assert_eq!(turn.voluntary(&window).unwrap(), None);
    turn.event(ACTION, json!({"mutated":true})).unwrap();
    assert!(!turn.fresh("old").unwrap());
}

#[test]
fn force_asks_for_ledger_once_then_obeys_the_hard_limit() {
    assert_eq!(force_plan(false, false, false, true), ForcePlan::Wait);
    assert_eq!(force_plan(true, false, false, true), ForcePlan::AskLedger);
    assert_eq!(force_plan(true, false, true, true), ForcePlan::Wait);
    assert_eq!(force_plan(true, false, false, false), ForcePlan::Wait);
    assert_eq!(force_plan(true, true, true, false), ForcePlan::Switch);
}

fn review_registration() -> SessionMcpRegistration {
    let server = AgyMcpServer::new();
    server.register_session("s", std::env::temp_dir(), Arc::new(harness_runtime::fake::FakeToolRunner::new()));
    let reg = server.inner.sessions.lock().unwrap().get("s").unwrap().clone();
    reg
}

#[tokio::test]
async fn review_fresh_request_precedes_prompt_to_refresh_ledger() {
    let (_dir, turn) = fixture();
    let reg = review_registration();
    turn.observe(&json!({"native":"old","request":"m","tokens":95})).await.unwrap();
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap(), json!({"switch":false}));
    let approved = turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap();
    assert_eq!(approved["requested"], true);
    // No actor in this fixture: hitting the preview is proof we selected the switch, not a nudge.
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap_err(), "No session actor");
}

#[tokio::test]
async fn review_failed_voluntary_attempt_does_not_disable_hard_limit() {
    let (_dir, turn) = fixture();
    let reg = review_registration();
    let failed = |forced| Pending { token:"t".into(), epoch:"epoch-1".into(), old:"old".into(), forced, tokens:100 };
    turn.observe(&json!({"native":"old","request":"m","tokens":101})).await.unwrap();
    turn.state.lock().await.pending = Some(failed(false));
    turn.control(&reg, json!({"op":"failed","message":"candidate startup failed"})).await.unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap_err(), "No session actor");
    turn.state.lock().await.pending = Some(failed(true));
    turn.control(&reg, json!({"op":"failed","message":"hard attempt failed"})).await.unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap()["switch"], false);
}

#[tokio::test]
async fn review_history_read_reattaches_trusted_screenshot_blob() {
    let (_dir, turn) = fixture();
    let reg = review_registration();
    let bytes = b"fixture screenshot bytes";
    let blob = turn.store.put_blob(bytes, "image/png").unwrap();
    let mut tool = ToolExecResult::ok_readonly("captured");
    tool.images.push(harness_types::ToolImage { blob, path: "capture.png".into(), width: 100, height: 50 });
    let lines = turn.finish_tool("run_code", json!({}), &tool, false).await;
    let seq: u64 = lines[0].trim_start_matches("[#").trim_end_matches(']').parse().unwrap();
    let recalled = turn.execute(&reg, "history", json!({"action":"read","seq":seq})).await;
    assert!(!recalled.is_error);
    assert_eq!(recalled.images, tool.images);
    let content = crate::runtime_bridge::tool_images::mcp_content(Some(&turn.store), &recalled, true).unwrap();
    assert_eq!(content[1]["data"], harness_providers::encode_base64(bytes));
    let search = turn.execute(&reg, "history", json!({"action":"search","query":"captured"})).await;
    assert!(search.images.is_empty());
}

#[test]
fn atomic_native_commit_is_visible_in_restart_replay() {
    let (_dir, turn) = fixture();
    let sid = SessionId::new("s");
    let mut tower = TowerEngine::new(ContextAssemblyConfig::default());
    let note = LedgerNoteEntry {
        id: "bridge-ledger-one".into(),
        kind: "progress".into(),
        task_key: Some("a".into()),
        status: Some("active".into()),
        content: "Work continues at the anchor".into(),
        evidence_seq: None,
        is_pinned: false,
    };
    harness_runtime::rewind::execute_store_record_note(&turn.store, &sid, &note).unwrap();
    tower.upsert_note(note.clone());
    let features = HarnessFeatures::default();
    assert!(features.enable_skeletal_handoff);
    let out = harness_runtime::rewind::execute_store_bridge_handoff(
        &turn.store,
        &sid,
        &mut tower,
        &features,
        &[],
        0,
        serde_json::from_value::<NativeHandoffCommit>(json!({
            "backend_kind":"claude-bridge","run_id":"r","old_ref":"old","new_ref":"new",
            "token":"token","input_tokens":256_000,"forced":true,"system_prompt":"Pinned prefix\n\n原文",
        })).unwrap(),
    )
    .unwrap();
    let restored = reconstruct_session_context_from_events(&turn.store, &sid).unwrap();
    assert_eq!(restored.tower_state.epoch_id, out.handoff.new_epoch_id);
    assert!(restored.tower_state.notes.iter().any(|n| n == &note));
    turn.store.read_with(|c| {
        let native: String=c.query_row("SELECT json_extract(value_json,'$.native_ref') FROM meta WHERE key='provider_resume:claude-bridge:s'",[],|r|r.get(0))?;
        let ack_matches: bool=c.query_row("SELECT CAST(m.value_json AS INTEGER)=e.gseq FROM meta m JOIN event e ON e.stream_id='s' AND e.type='context.activated' WHERE m.key='context_ack:claude-bridge:s'",[],|r|r.get(0))?;
        assert_eq!(native,"new");
        let prefix: Option<String> = c.query_row("SELECT json_extract(value_json,'$.system_prompt') FROM meta WHERE key='provider_resume:claude-bridge:s'",[],|r|r.get(0))?;
        assert_eq!(prefix.as_deref(), Some("Pinned prefix\n\n原文"));
        assert!(ack_matches);
        Ok(())
    }).unwrap();
}
