use super::*;
use harness_runtime::{reconstruct_session_context_from_events, ContextAssemblyConfig, TowerEngine};
use harness_types::{features::HarnessFeatures, SessionId};

mod anchors;
mod auto_wake;
mod experience;
mod handoff;
mod history;
mod ledger;
mod mistakes;
mod open_request;
mod timing;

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
    let mut turn =
        WindowTurn::new("catalog".into(), "s".into(), "r".into(), "claude-bridge".into(), store, dispatcher, Some(100))
            .unwrap();
    turn.limit = 100;
    turn.thresholds = ContextThresholds::default();
    turn.cooldown = 30;
    (dir, turn)
}

fn append_ledger_fixture(turn: &WindowTurn, id: usize, task: &str, status: &str) {
    let stored_status = match status {
        "in_progress" => "active",
        "superseded" => "revoked",
        other => other,
    };
    let note = LedgerNoteEntry {
        id: format!("bridge-ledger-fixture-{id}"),
        kind: "progress".into(),
        task_key: Some(task.into()),
        status: Some(stored_status.into()),
        content: json!({"task_id":task, "status":status, "revision":id}).to_string(),
        evidence_seq: None,
        is_pinned: false,
    };
    harness_runtime::rewind::execute_store_record_note(&turn.store, &SessionId::new(&turn.session), &note).unwrap();
}

// Keep a real actor and store alive across prepare + commit, with no provider or timing races.
async fn active_window_fixture(
) -> (tempfile::TempDir, WindowTurn, SessionMcpRegistration, impl std::future::Future<Output = ()>) {
    use harness_runtime::{
        FakeBackend, FakeStepScript, FakeToolRunner, SessionActorConfig, SessionActorHandle, TierRouterConfig,
        TurnRequest,
    };
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};
    use tokio::sync::Notify;

    let (dir, mut turn) = fixture();
    let sid = SessionId::new(&turn.session);
    let router = TierRouterConfig {
        session_id: sid.clone(),
        baseline_tier: Tier::Low,
        tier_bindings: vec![TierBindingInfo {
            tier: Tier::Low,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fixture"),
                model_id: "fixture".into(),
                default_thinking: ThinkingLevel::Off,
            },
            fallback: None,
        }],
        enabled_pool: vec![],
    };
    let config = SessionActorConfig::new(sid, HarnessFeatures::default(), router)
        .with_store(Arc::new(turn.store.clone()))
        .with_context_config(ContextAssemblyConfig::default());
    let backend = Arc::new(FakeBackend::default());
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let ready = started.notified();
    backend.push_script(FakeStepScript::text("done").with_barriers(started.clone(), release.clone()));
    let actor = SessionActorHandle::spawn(config, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let done = actor.submit_turn_channel(TurnRequest::new("Keep working")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), ready).await.expect("fake turn started");
    turn.run = backend.recorded_requests()[0].run_id.to_string();
    let mut reg = review_registration();
    reg.actor = Some(actor.downgrade());
    let finish = async move {
        release.notify_one();
        done.await.unwrap().unwrap();
        actor.shutdown().await.unwrap();
    };
    (dir, turn, reg, finish)
}

fn review_registration() -> SessionMcpRegistration {
    let server = BridgeMcpServer::new();
    server.register_session("s", std::env::temp_dir(), Arc::new(harness_runtime::fake::FakeToolRunner::new())).unwrap();
    let reg = server.inner.sessions.lock().unwrap().get("s").unwrap().clone();
    reg
}

fn api_turn(claude: &WindowTurn) -> WindowTurn {
    let mut turn = WindowTurn::automatic(
        String::new(),
        claude.session.clone(),
        claude.run.clone(),
        claude.store.clone(),
        claude.dispatcher.clone(),
        Some(claude.limit),
    )
    .with_in_turn(None, false);
    turn.thresholds = ContextThresholds::default();
    turn
}

fn progress_entry() -> Value {
    json!({"task_id":"t","title":"Task","status":"in_progress","text":"Did part one","next_step":"Do part two",
        "standing":"Always run the self check."})
}

fn record_auto_ledger(turn: &WindowTurn, id: &str, status: &str, next_step: &str) {
    let note = LedgerNoteEntry {
        id: id.into(),
        kind: "progress".into(),
        task_key: Some("task".into()),
        status: Some(if status == "in_progress" { "active" } else { status }.into()),
        content: json!({"task_id":"task","title":"Test", "status":status,"text":"Read sources","next_step":next_step})
            .to_string(),
        evidence_seq: None,
        is_pinned: false,
    };
    harness_runtime::rewind::execute_store_record_note(&turn.store, &SessionId::new(&turn.session), &note).unwrap();
    let native = if turn.kind() == WindowKind::ClaudeSdk { "old" } else { &turn.run };
    turn.event("context.bridge_ledger", json!({"native":native,"note_id":id})).unwrap();
}
