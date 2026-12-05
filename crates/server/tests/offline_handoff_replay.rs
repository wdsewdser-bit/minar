use harness_context::LedgerNoteEntry;
use harness_runtime::{ContextAssemblyConfig, TowerEngine, rewind::{
    NativeHandoffCommit, execute_store_bridge_handoff, execute_store_record_note,
}};
use harness_store::{CreateSessionRequest, RecordMessageRequest, Store, StoreConfig};
use harness_types::{EventId, MessageId, RunId, SessionId, Tier, WorkspaceId, features::HarnessFeatures};
use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn synthetic_cut_is_read_only_and_cli_prints_aggregates_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = StoreConfig::new(dir.path());
    cfg.simulated_free_bytes = Some(20 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let session = SessionId::new("synthetic-session-key");
    let workspace = WorkspaceId::new("synthetic-workspace-key");
    let run = RunId::new("synthetic-run-key");
    let features = HarnessFeatures::default();
    store.write_with(|tx, _| {
        tx.execute("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('synthetic-workspace-key','fixture','fixture',1)", [])?;
        Ok(())
    }).unwrap();
    store.create_session(CreateSessionRequest {
        session_id: session.clone(), workspace_id: workspace, title: "fixture".into(),
        baseline_tier: Tier::Low, backend_id: "claude-bridge".into(), model_id: "fixture".into(),
        features_json: json!(features), policy_json: json!({}), settings_json: json!({}),
        created_at_ms: 1, event_id: EventId::new("synthetic-create"), command: None,
    }).unwrap();
    let created = json!({"features":features}).to_string();
    store.write_with(move |tx, _| {
        tx.execute("UPDATE event SET payload_json=?1 WHERE event_id='synthetic-create'", [created])?;
        Ok(())
    }).unwrap();
    store.record_message(RecordMessageRequest {
        message_id: MessageId::new("synthetic-user"), session_id: session.clone(), run_id: Some(run),
        role: "user".into(), body_bytes: b"synthetic request never print".to_vec(),
        media_type: "text/plain".into(), skeletal_summary: String::new(), rationale_text: String::new(),
        is_pinned: false, complete: true, at_ms: 2, event_id: EventId::new("synthetic-user-event"),
    }).unwrap();
    let note = |id: &str, text: &str, anchors: Value| LedgerNoteEntry {
        id: format!("bridge-ledger-{id}"), kind: "progress".into(), task_key: Some("secret-task-fixture".into()),
        status: Some("active".into()), is_pinned: false, evidence_seq: None,
        content: json!({"task_id":"secret-task-fixture", "title":"Synthetic", "status":"in_progress",
            "text":text,"next_step":"secret-step-fixture","anchors":anchors}).to_string(),
    };
    let text = "合成正文";
    let first = note("before", text, json!([{"path":"synthetic-only", "text":"historical anchor"}]));
    execute_store_record_note(&store, &session, &first).unwrap();
    let mut engine = TowerEngine::new(ContextAssemblyConfig::new("offline-replay").with_max_output_reserve(0));
    engine.upsert_note(first);
    execute_store_bridge_handoff(&store, &session, &mut engine, &features, &[], 0, NativeHandoffCommit {
        backend_kind: "claude-bridge".into(), run_id: "synthetic-run-key".into(),
        old_ref: "synthetic-old".into(), new_ref: "synthetic-new".into(),
        token: "synthetic-token".into(), input_tokens: 4, forced: false, system_prompt: None,
    }).unwrap();
    execute_store_record_note(&store, &session, &note("future", "future fixture content", json!([]))).unwrap();
    store.shutdown().unwrap();

    // Exercise escaped SQLite URI paths on both Windows and Unix.
    let db = dir.path().join("合成 # replay.sqlite");
    fs::copy(dir.path().join("database.sqlite"), &db).unwrap();
    let bytes = fs::read(&db).unwrap();
    let files = || {
        let mut names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|r| r.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let before = files();
    let bin = env!("CARGO_BIN_EXE_handoff-replay");
    let output = Command::new(bin).arg("--db").arg(&db).arg("--candidate").arg(bin).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.stderr.is_empty());
    let raw = String::from_utf8(output.stdout).unwrap();
    for private in ["synthetic-session-key","secret-task-fixture","secret-step-fixture",text,
        "future fixture content","synthetic request never print","historical anchor"] {
        assert!(!raw.contains(private));
    }
    let v: Value = serde_json::from_str(&raw).unwrap();
    let a = &v["baseline"];
    assert_eq!(a["cuts"], 1);
    assert_eq!(a["duplicate_ledger_body_utf8_bytes"]["p50"], text.len());
    assert_eq!(a["section_bytes_including_labels"]["anchors"]["unknown"], 1);
    assert_eq!(a["section_bytes_including_labels"]["reconstructed_packet"]["unknown"], 1);
    assert_eq!(v["comparison"]["paired_cuts"], 1);
    assert_eq!(v["comparison"]["tower_tier1_or_ledger"]["comparable_cuts"], 1);
    assert_eq!(v["comparison"]["tower_tier1_or_ledger"]["items"]["current_steps"]["lost"], 0);
    assert_eq!(fs::read(&db).unwrap(), bytes);
    assert_eq!(before, files());
    fs::write(dir.path().join("合成 # replay.sqlite-wal"), b"synthetic uncheckpointed data").unwrap();
    let rejected = Command::new(bin).arg("--db").arg(&db).output().unwrap();
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains(dir.path().to_str().unwrap()));
}
