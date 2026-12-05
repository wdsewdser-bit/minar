use harness_context::LedgerNoteEntry;
use harness_runtime::{ContextAssemblyConfig, TowerEngine, rewind::{
    execute_store_bridge_handoff, execute_store_record_note,
}};
use harness_store::{CreateSessionRequest, RecordMessageRequest, Store, StoreConfig};
use harness_types::{Block, EventId, MessageId, SessionId, Tier, WorkspaceId, features::HarnessFeatures};
use serde_json::{Value, json};
use std::{fs, process::Command};

fn append_event(store: &Store, session: &SessionId, kind: &str, run: Option<&str>, payload: Value) -> u64 {
    let (session, kind, run) = (session.to_string(), kind.to_owned(), run.map(str::to_owned));
    store.write_with(move |tx, _| {
        let seq: u64 = tx.query_row("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq",
            [&session], |r| r.get(0))?;
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
            VALUES (?1,?2,?3,?4,1,?3,?5,?6)",
            (format!("fixture-event-{seq}"), session, seq, kind, run, payload.to_string()))?;
        Ok(seq)
    }).unwrap()
}

#[test]
fn synthetic_cut_is_read_only_and_cli_prints_aggregates_only() {
    check_cut(Some(false));
}

#[test]
fn actions_remain_comparable_when_the_request_is_unknown() {
    check_cut(None);
}

#[test]
fn first_automatic_cut_uses_the_origin_run_for_actions() {
    check_cut(Some(true));
}

fn check_cut(automatic: Option<bool>) {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = StoreConfig::new(dir.path());
    cfg.simulated_free_bytes = Some(20 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let session = SessionId::new("synthetic-session-key");
    let workspace = WorkspaceId::new("synthetic-workspace-key");
    let run = "synthetic-run-key";
    let origin_run = "synthetic-origin-run";
    let request = "synthetic request never print";
    let wake_prompt = "已换窗。请读账本，只做最近一条进行中台账记录里的 next_step；如果没有 next_step，就停下并汇报。不要重做已完成的工作，也不要开始其他任务。";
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
        message_id: MessageId::new("synthetic-user"), session_id: session.clone(), run_id: None,
        role: "user".into(), body_bytes: request.as_bytes().to_vec(),
        media_type: "text/plain".into(), skeletal_summary: String::new(), rationale_text: String::new(),
        is_pinned: false, complete: true, at_ms: 2, event_id: EventId::new("synthetic-user-event"),
    }).unwrap();
    let action = |run, name: &str| {
        append_event(&store, &session, "context.bridge_action", Some(run),
            json!({"name":name,"input":"fixture action input","output":"fixture action output","is_error":false}))
    };
    let origin_seq = action(origin_run, "synthetic-origin-action");
    if let Some(wake) = automatic {
        let model_content_ref = store.put_blob(
            &serde_json::to_vec(&vec![Block::Text { text: request.into() }]).unwrap(),
            "application/json").unwrap();
        let mut input = json!({"input_id":"synthetic-input","message_id":"synthetic-user",
            "content_deferred":true,"model_content_ref":model_content_ref});
        if wake {
            input["notification"] = json!({"kind":"context.auto_handoff","origin_run":origin_run});
        }
        append_event(&store, &session, "input.enqueued", None, input);
        append_event(&store, &session, "run.started", Some(run), json!({
            "run_id":run,"input_ids":["synthetic-input"],"epoch_id":"fixture",
            "tier":Tier::Low,"backend":"claude-bridge","model":"fixture",
            "thinking":"low","authorization_ref":"local",
            "budget_ref":harness_types::BlobRef::from_bytes(b"{}", "application/json")
        }));
    }
    let same_run_seq = if automatic == Some(true) { None } else { Some(action(run, "synthetic-same-run-action")) };
    let note = |id: &str, task: &str, text: &str, anchors: Value| LedgerNoteEntry {
        id: format!("bridge-ledger-{id}"), kind: "progress".into(), task_key: Some(task.into()),
        status: Some("active".into()), is_pinned: false, evidence_seq: None,
        content: serde_json::to_string_pretty(&json!({"task_id":task,
            "title":"Identical synthetic metadata long enough for line deduplication",
            "status":"in_progress", "text":text,"next_step":"secret-step-fixture","anchors":anchors})).unwrap(),
    };
    let task = "secret-task-fixture";
    let texts = ["合成正文", "第二条合成正文"];
    let first = note("before", task, texts[0], json!([{"path":"synthetic-only", "text":"historical anchor"}]));
    let second = note("also-before", "another-fixture-task", texts[1], json!([]));
    execute_store_record_note(&store, &session, &first).unwrap();
    execute_store_record_note(&store, &session, &second).unwrap();
    let mut engine = TowerEngine::new(ContextAssemblyConfig::new("offline-replay").with_max_output_reserve(0));
    engine.upsert_note(first);
    engine.upsert_note(second);
    // Use the common persisted input shape so additive optional fields in the
    // runtime commit type don't couple this offline fixture to another PR.
    let migration = serde_json::from_value(json!({
        "backend_kind": "claude-bridge", "run_id": run,
        "old_ref": "synthetic-old", "new_ref": "synthetic-new",
        "token": "synthetic-token", "input_tokens": 4, "forced": false, "system_prompt": null,
    })).unwrap();
    execute_store_bridge_handoff(&store, &session, &mut engine, &features, &[], 0, migration).unwrap();
    execute_store_record_note(&store, &session, &note("future", task, "future fixture content", json!([]))).unwrap();
    action(run, "synthetic-future-action");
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
    for private in ["synthetic-session-key","secret-task-fixture","secret-step-fixture",texts[0],texts[1],
        "future fixture content","synthetic request never print","historical anchor",
        "fixture action output","synthetic-same-run-action","synthetic-origin-action"] {
        assert!(!raw.contains(private));
    }
    let v: Value = serde_json::from_str(&raw).unwrap();
    let a = &v["baseline"];
    let sections = &a["section_bytes_including_labels"];
    let (seq, name) = if let Some(same) = same_run_seq {
        (same, "synthetic-same-run-action")
    } else {
        (origin_seq, "synthetic-origin-action")
    };
    let expected_actions = json!([{"seq":seq,"name":name,"input":"fixture action input",
        "result":"fixture action output","error":false}]).to_string().len()
        + "\n\nRecent completed actions:\n".len();
    assert_eq!(sections["actions"]["p50"], expected_actions);
    if let Some(wake) = automatic {
        let expected_request = if wake { wake_prompt } else { request };
        assert_eq!(sections["request"]["p50"], "\n\nContinuation request:\n".len() + expected_request.len());
    } else {
        assert_eq!(sections["request"]["unknown"], 1);
    }
    assert_eq!(a["cuts"], 1);
    assert_eq!(a["duplicate_ledger_body_count"]["p50"], 2);
    assert_eq!(a["duplicate_ledger_body_utf8_bytes"]["p50"], texts.iter().map(|s| s.len()).sum::<usize>());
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
