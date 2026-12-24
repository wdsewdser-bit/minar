//! A session rebuilt from its stored events is the one that was running.

use std::fs;
use std::sync::Arc;

use harness_context::{HandoffReason, HotFileEntry, LedgerNoteEntry};
use harness_runtime::{
    execute_store_pin_toggle, execute_store_skeletal_handoff, reconstruct_session_context_from_events,
    ActorCompactRequest, ActorRevertRequest, ContextRevertMode, RevertTarget, SessionActorConfig, SessionActorHandle,
    ToolExecResult, TowerEngine, TurnRequest,
};
use harness_store::{Store, StoreConfig};
use harness_types::events::{PinTargetKind, PreflightCompileStatus, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{CallId, HarnessFeatures, ModelEvent, RequestCapabilities, SessionId, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::open_store_with_session;
use crate::support::scripted::{usage_step, RecordingBackend, ScriptedStep, ScriptedToolRunner};

#[test]
fn rebuild_preserves_failed_preflight_on_sealed_checkpoint() {
    use harness_runtime::rewind::{persist_turn_commit, StoreTurnCommitRequest};
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("preflight-rebuild");
    let store = open_store_with_session(tmp.path(), &root, &sid, &WorkspaceId::new("preflight-ws"));
    let online = persist_turn_commit(
        &store,
        &mut StoreTurnCommitRequest {
            session_id: sid.clone(),
            run_id: harness_types::RunId::new("pf-run"),
            messages: vec![],
            prior_window_messages: vec![],
            extracted_notes: vec![],
            checkpoint_id: harness_types::CheckpointId::new("pf-checkpoint"),
            is_tx_start: true,
            has_applied_writes: true,
            preflight_status: Some(PreflightCompileStatus::Failed),
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
            tower_state: Default::default(),
            context_hash: String::new(),
            at_ms: 100,
        },
    )
    .unwrap();
    let rebuilt = reconstruct_session_context_from_events(&store, &sid).unwrap();
    let restored = rebuilt.checkpoints.iter().find(|cp| cp.checkpoint_id == online.checkpoint.checkpoint_id).unwrap();
    assert_eq!(online.checkpoint.preflight_status, Some(PreflightCompileStatus::Failed));
    assert_eq!(restored.preflight_status, online.checkpoint.preflight_status);
}

#[test]
fn part_compaction_rewind_rebuild_matches_every_original_cut() {
    use harness_runtime::rewind::reconstruct_session_context_up_to;
    use harness_store::part_compaction::{compact_run, gseq_at_seq};
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("packed-rewind");
    let store = open_store_with_session(tmp.path(), &root, &sid, &WorkspaceId::new("packed-ws"));
    store.write_with(|tx,_| {
        for (seq,text) in [(2,"中"),(3,"🙂"),(4,"尾")] {
            tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES (?1,'packed-rewind',?2,'message.part',1,?2,'r',?3)",
                (format!("part-{seq}"),seq,json!({"message_id":"m","text":text}).to_string()))?;
        }
        tx.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES ('finished','packed-rewind',5,'run.finished',1,5,'r','{}')",[])?;
        tx.execute("UPDATE stream SET last_seq=5 WHERE id='packed-rewind'",[])?;
        Ok(())
    }).unwrap();
    let cuts: Vec<_> = (1..=5)
        .map(|seq| {
            let gseq = store.read_with(|c| gseq_at_seq(c, sid.as_str(), seq)).unwrap();
            (seq, gseq, reconstruct_session_context_up_to(&store, &sid, Some(seq), None).unwrap())
        })
        .collect();
    assert_eq!(store.write_with(|tx, _| compact_run(tx, "packed-rewind", "r")).unwrap(), 2);
    for (seq, gseq, before) in cuts {
        assert_eq!(before.last_seq, seq);
        assert_eq!(store.read_with(|c| gseq_at_seq(c, sid.as_str(), seq)).unwrap(), gseq);
        assert_eq!(reconstruct_session_context_up_to(&store, &sid, Some(seq), None).unwrap(), before);
        assert_eq!(reconstruct_session_context_up_to(&store, &sid, None, Some(gseq)).unwrap(), before);
    }
}

#[test]
fn chapter_replay_deduplicates_ranges_not_labels() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let sid = SessionId::new("chapter-replay");
    let wid = WorkspaceId::new("chapter-replay-ws");
    let store = open_store_with_session(tmp.path(), &ws_root, &sid, &wid);
    let mut expected = Vec::new();
    for (index, label, start) in [(0, "chap-ep1-1", 1), (1, "chap-ep1-1", 4), (2, "chap-ep1-2", 4)] {
        let card = harness_context::ChapterCard {
            id: label.into(),
            start_seq: start,
            end_seq: start + 1,
            title: "Chapter".into(),
            user_quotes: vec![],
            outcome_summary: "Summary".into(),
            token_count: 4,
        };
        let card_ref = store.put_blob(&serde_json::to_vec(&card).unwrap(), "application/json").unwrap();
        let event = serde_json::to_value(harness_types::PersistentEvent::ChapterSealed {
            chapter_id: harness_types::ChapterId::new(label),
            session_id: sid.clone(),
            start_seq: card.start_seq,
            end_seq: card.end_seq,
            title: card.title.clone(),
            token_count: card.token_count,
            card_ref,
        })
        .unwrap();
        let stream = sid.clone();
        store
            .write_with(move |tx, _| {
                tx.execute(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                 SELECT ?1,id,last_seq+1,'chapter.sealed',1,0,?2 FROM stream WHERE id=?3",
                    (format!("chapter-replay-event-{index}"), event["data"].to_string(), stream.as_str()),
                )?;
                tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [stream.as_str()])?;
                Ok(())
            })
            .unwrap();
        if index < 2 {
            expected.push(card);
        }
    }
    let replay = reconstruct_session_context_from_events(&store, &sid).unwrap();
    assert_eq!(replay.tower_state.chapter_cards, expected);
    store.shutdown().unwrap();
}

#[tokio::test]
async fn event_sourced_reconstruction_recovers_window_pins_notes_and_chapters_across_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-replay".to_string());
    let workspace_id = WorkspaceId("ws-replay".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend1 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Investigated cache stability.\n<note kind=\"decision\" task=\"cache\" status=\"active\">Lock Layer 3 prefix per epoch</note>".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string() , native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Second turn reply ready for chapter compression.".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string() , native_finish_reason: None },
                ],
            },
        ],
    ));
    let ctx_cfg = test_context_config(200_000, ContextLimits::default());
    let cfg1 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id.clone(), ws_root.clone())
            .with_context_config(ctx_cfg.clone());
    let h1 = SessionActorHandle::spawn(cfg1, backend1, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    h1.submit_turn(TurnRequest::new(
        r#"Is <note kind="decision" task="example">DO_NOT_PERSIST_USER_EXAMPLE</note> valid?"#,
    ))
    .await
    .unwrap();
    let snap1 = h1.context_snapshot().await.unwrap();
    assert!(
        snap1.tower_state.notes.iter().any(|n| n.content == "Lock Layer 3 prefix per epoch"),
        "assistant notes should be captured"
    );
    assert!(
        snap1.tower_state.notes.iter().all(|n| !n.content.contains("DO_NOT_PERSIST_USER_EXAMPLE")),
        "user examples are not ledger notes"
    );
    let first_user_msg_id = snap1.window_messages[0].id.0.clone();

    let pin_out = h1.toggle_pin(PinTargetKind::Message, &first_user_msg_id, true).await.unwrap();
    assert!(pin_out.pinned && pin_out.changed);

    h1.submit_turn(TurnRequest::new(format!(
        "Turn 2 bulk history: {}",
        "architecture constraint detail ".repeat(1_200)
    )))
    .await
    .unwrap();
    h1.submit_turn(TurnRequest::new(format!("Turn 3 bulk history: {}", "implementation plan analysis ".repeat(1_200))))
        .await
        .unwrap();

    // A handoff writes a chapter card and starts a new epoch.
    let compact_out = h1
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert_eq!(compact_out.epoch_no, 2);
    let snap_before_drop = h1.context_snapshot().await.unwrap();
    assert_eq!(snap_before_drop.tower_state.chapter_cards.len(), 1);
    h1.shutdown().await.unwrap();

    // A restart: everything comes from the stored events.
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tower_state.epoch_no, 2);
    assert_eq!(reconstructed.tower_state.chapter_cards.len(), 1);
    assert!(
        reconstructed.tower_state.pinned_items.iter().any(|p| p.kind == "message" && p.id == first_user_msg_id),
        "pinned message must reconstruct across restart"
    );
    assert!(
        reconstructed.tower_state.notes.iter().any(|n| n.content.contains("Lock Layer 3 prefix per epoch")),
        "inline note must reconstruct across restart"
    );

    let backend2 = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(ctx_cfg)
            .with_reconstructed_context(reconstructed);
    let h2 = SessionActorHandle::spawn(cfg2, backend2, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let snap_after_restart = h2.context_snapshot().await.unwrap();
    assert_eq!(snap_after_restart.epoch_no, snap_before_drop.epoch_no);
    assert_eq!(snap_after_restart.tower_state.chapter_cards, snap_before_drop.tower_state.chapter_cards);
    assert_eq!(snap_after_restart.tower_state.sealed_layer3_text, snap_before_drop.tower_state.sealed_layer3_text);
    h2.shutdown().await.unwrap();
}

#[tokio::test]
async fn store_close_and_reopen_repeats_ops_without_uid_collision_and_handoff_is_cow() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-reopen-uid".to_string());
    let workspace_id = WorkspaceId("ws-reopen-uid".to_string());

    {
        let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

        let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
        let tools = Arc::new(ScriptedToolRunner::new(vec![]));
        let cfg =
            SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
                .with_store(Arc::clone(&store))
                .with_workspace(workspace_id.clone(), ws_root.clone())
                .with_context_config(test_context_config(200_000, ContextLimits::default()));
        let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

        handle.submit_turn(TurnRequest::new("First process turn")).await.unwrap();
        let snap1 = handle.context_snapshot().await.unwrap();
        let msg_id = snap1.window_messages[0].id.0.clone();
        handle.toggle_pin(PinTargetKind::Message, msg_id, true).await.unwrap();
        handle
            .compact(ActorCompactRequest {
                mode: CompactMode::SkeletalHandoff,
                target_checkpoint_id: None,
                explicit_squash_requested: false,
            })
            .await
            .unwrap();
        handle.shutdown().await.unwrap();
        store.shutdown().unwrap();
    }

    // Reopen the same database file: a turn, a pin, a handoff and a squash must find free ids.
    let store2 = Arc::new(Store::open(StoreConfig::new(tmp.path().join("store"))).unwrap());
    let reconstructed = reconstruct_session_context_from_events(&store2, &session_id).unwrap();
    let backend2 = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools2 = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store2))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
            .with_reconstructed_context(reconstructed);
    let handle2 = SessionActorHandle::spawn(cfg2, backend2, tools2).unwrap();

    let t2 = handle2.submit_turn(TurnRequest::new("Second process turn")).await.unwrap();
    assert_eq!(t2.status, RunStatus::Succeeded);
    let snap2 = handle2.context_snapshot().await.unwrap();
    let msg2_id = snap2.window_messages[0].id.0.clone();
    handle2.toggle_pin(PinTargetKind::Message, msg2_id, true).await.unwrap();
    handle2
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    handle2
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: None,
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    handle2.shutdown().await.unwrap();

    // A failed transaction must leave the running tower and the window untouched.
    let mut engine = TowerEngine::new(test_context_config(200_000, ContextLimits::default()));
    let snap_before = engine.state().clone();
    let mut msgs = snap2.window_messages.clone();
    let msgs_before = msgs.clone();
    assert!(execute_store_skeletal_handoff(
        &store2,
        &SessionId("missing-session".to_string()),
        &mut engine,
        &HarnessFeatures::default(),
        &msgs,
        HandoffReason::UrgeThreshold,
        0,
    )
    .is_err());
    assert_eq!(engine.state(), &snap_before);

    if let Some(first_id) = msgs.first().map(|m| m.id.0.clone()) {
        assert!(execute_store_pin_toggle(
            &store2,
            &SessionId("missing-session".to_string()),
            &mut engine,
            &HarnessFeatures::default(),
            &mut msgs,
            PinTargetKind::Message,
            &first_id,
            false,
        )
        .is_err());
    }
    assert_eq!(engine.state(), &snap_before);
    assert_eq!(msgs, msgs_before);
    store2.shutdown().unwrap();
}

#[tokio::test]
async fn normal_turns_with_note_and_hot_file_are_prefix_identical_after_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-restart-parity".to_string());
    let workspace_id = WorkspaceId("ws-restart-parity".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend1 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            tool_call_step("c1"),
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: r#"Implemented parser.
<note kind="progress" task="t1" status="active">Parser done</note>"#
                            .to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools1 = Arc::new(ScriptedToolRunner::new(vec![touching("src/lib.rs", "abc12345")]));
    let cfg1 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id.clone(), ws_root.clone())
            .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let h1 = SessionActorHandle::spawn(cfg1, Arc::clone(&backend1), tools1).unwrap();

    let online = h1.submit_turn(TurnRequest::new("Turn 1 normal")).await.unwrap();
    h1.record_note(LedgerNoteEntry {
        id: "rpc-note-1".to_string(),
        kind: "decision".to_string(),
        task_key: None,
        status: Some("active".to_string()),
        content: "Keep zero external deps".to_string(),
        evidence_seq: None,
        is_pinned: false,
    })
    .await
    .unwrap();

    let online_snap = h1.context_snapshot().await.unwrap();
    assert_eq!(online_snap.tower_state.hot_files.len(), 1);
    h1.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    let backend2 = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools2 = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
            .with_reconstructed_context(reconstructed);
    let h2 = SessionActorHandle::spawn(cfg2, Arc::clone(&backend2), tools2).unwrap();

    let restarted_snap = h2.context_snapshot().await.unwrap();
    assert_eq!(restarted_snap.tower_state.notes, online_snap.tower_state.notes);
    assert_eq!(restarted_snap.tower_state.hot_files, online_snap.tower_state.hot_files);
    assert_eq!(restarted_snap.tower_state.sealed_layer3_text, online_snap.tower_state.sealed_layer3_text);

    // The next request extends the last one of the old process, so the provider cache still matches.
    let restarted = h2.submit_turn(TurnRequest::new("Turn 2 after the restart")).await.unwrap();
    assert!(online.prefix_blake3.is_some());
    assert_eq!(restarted.prefix_blake3, online.prefix_blake3);
    let sent_before = backend1.requests().pop().unwrap();
    let sent_after = backend2.requests().remove(0);
    assert_eq!(sent_after.system_layers, sent_before.system_layers);
    assert_eq!(sent_after.tools_schema, sent_before.tools_schema);
    // seq is not sent: it is provisional until the turn is stored.
    let content =
        |messages: &[harness_types::Message]| messages.iter().map(|m| (m.role, m.blocks.clone())).collect::<Vec<_>>();
    assert_eq!(content(&sent_after.messages[..sent_before.messages.len()]), content(&sent_before.messages));

    h2.shutdown().await.unwrap();
}

#[tokio::test]
async fn hot_file_pin_after_context_revert_matches_replay_on_immediate_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-hotfile-revert-pin-parity".to_string());
    let workspace_id = WorkspaceId("ws-hotfile-revert-pin-parity".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let backend = RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            tool_call_step("c1"),
            usage_step("touched"),
            usage_step("after pin"),
            tool_call_step("c2"),
            usage_step("touched again"),
        ],
    );
    let tools = ScriptedToolRunner::new(vec![touching("src/pinned.rs", "rev1"), touching("src/pinned.rs", "rev2")]);
    let handle = SessionActorHandle::spawn(cfg, Arc::new(backend), Arc::new(tools)).unwrap();

    // 1. A turn touches the file; its checkpoint holds the file without a pin.
    handle.submit_turn(TurnRequest::new("Checkpoint before pin")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // 2. Pin the file (file_workset.is_pinned is now 1).
    let pin = handle.toggle_pin(PinTargetKind::FileSlice, "src/pinned.rs".to_string(), true).await.unwrap();
    assert!(pin.changed);
    assert!(handle.context_snapshot().await.unwrap().tower_state.hot_files[0].is_pinned);

    // 3. One more turn, then a context-only revert to that checkpoint: the pin must be gone online.
    handle.submit_turn(TurnRequest::new("After pin")).await.unwrap();
    handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    let after_revert = handle.context_snapshot().await.unwrap();
    assert_eq!(after_revert.tower_state.hot_files.len(), 1);
    assert!(
        !after_revert.tower_state.hot_files[0].is_pinned,
        "revert to the pre-pin checkpoint must drop the Pin online"
    );

    // 4. A later turn touches the same file again, still without a pin.
    handle.submit_turn(TurnRequest::new("Touch it again")).await.unwrap();

    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(online.tower_state.hot_files.len(), 1);
    assert_eq!(online.tower_state.hot_files[0].rev_short, "rev2");
    assert!(
        !online.tower_state.hot_files[0].is_pinned,
        "Store must not resurrect the stale DB pin over the online state"
    );

    // 5. Restart at once: the replayed pin state must match the online one.
    handle.shutdown().await.unwrap();
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(
        reconstructed.tower_state.hot_files, online.tower_state.hot_files,
        "event replay must adopt the hot_file_upsert payload verbatim"
    );

    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
            .with_reconstructed_context(reconstructed);
    let handle2 = SessionActorHandle::spawn(
        cfg2,
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let restarted = handle2.context_snapshot().await.unwrap();
    assert_eq!(restarted.tower_state.hot_files, online.tower_state.hot_files);
    handle2.shutdown().await.unwrap();
}

fn tool_call_step(call_id: &str) -> ScriptedStep {
    ScriptedStep {
        events: vec![ModelEvent::ToolCall {
            call_id: CallId::new(call_id),
            name: "run_code".to_string(),
            input: json!({}),
        }],
    }
}

/// A read-only tool result that reports `path` as touched, which is how files enter the hot list.
fn touching(path: &str, rev_short: &str) -> ToolExecResult {
    ToolExecResult::ok_readonly("ok").with_hot_files(vec![HotFileEntry {
        path_display: path.to_string(),
        rev_short: rev_short.to_string(),
        last_touched_seq: 0,
        is_pinned: false,
    }])
}

#[tokio::test]
async fn tool_exec_result_hot_files_persist_to_workset_preserve_pin_and_replay_on_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-tool-hotfile".to_string());
    let workspace_id = WorkspaceId("ws-tool-hotfile".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![ModelEvent::ToolCall {
                    call_id: CallId::new("c1"),
                    name: "run_code".to_string(),
                    input: json!({}),
                }],
            },
            ScriptedStep { events: vec![ModelEvent::TextDelta { text: "turn1-done".to_string() }] },
            ScriptedStep {
                events: vec![ModelEvent::ToolCall {
                    call_id: CallId::new("c2"),
                    name: "run_code".to_string(),
                    input: json!({}),
                }],
            },
            ScriptedStep { events: vec![ModelEvent::TextDelta { text: "turn2-done".to_string() }] },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![
        ToolExecResult::ok_readonly("batch1").with_hot_files(vec![
            HotFileEntry {
                path_display: "src/a.rs".to_string(),
                rev_short: "aaaa1111".to_string(),
                last_touched_seq: 0,
                is_pinned: false,
            },
            HotFileEntry {
                path_display: "src/b.rs".to_string(),
                rev_short: "bbbb1111".to_string(),
                last_touched_seq: 0,
                is_pinned: false,
            },
        ]),
        ToolExecResult::ok_readonly("batch2").with_hot_files(vec![HotFileEntry {
            path_display: "src/a.rs".to_string(),
            rev_short: "aaaa2222".to_string(),
            last_touched_seq: 0,
            is_pinned: false,
        }]),
    ]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Read and edit")).await.unwrap();

    // Pin src/a.rs, then run turn 2 touching src/a.rs again: pin must be preserved.
    let pin = handle.toggle_pin(PinTargetKind::FileSlice, "src/a.rs".to_string(), true).await.unwrap();
    assert!(pin.changed);

    handle.submit_turn(TurnRequest::new("Edit a.rs again")).await.unwrap();

    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(online.tower_state.hot_files.len(), 2);
    let a = online.tower_state.hot_files.iter().find(|f| f.path_display == "src/a.rs").unwrap();
    assert_eq!(a.rev_short, "aaaa2222");
    assert!(a.is_pinned);
    assert!(a.last_touched_seq > 0);

    // Verify file_workset SQLite rows
    let rows: Vec<(String, String, i64)> = store
        .read_with(|c| {
            let mut q = c.prepare("SELECT path_display, rev_short, is_pinned FROM file_workset WHERE session_id = ?1 ORDER BY path_display")?;
            let mapped = q.query_map([session_id.as_str()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            Ok(mapped.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(
        rows,
        vec![("src/a.rs".to_string(), "aaaa2222".to_string(), 1), ("src/b.rs".to_string(), "bbbb1111".to_string(), 0),]
    );

    // Verify restart replay parity
    handle.shutdown().await.unwrap();
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tower_state.hot_files, online.tower_state.hot_files);
}

#[tokio::test]
async fn bridge_task_append_order_survives_sealed_checkpoint_and_replayed_tail() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("bridge-order");
    let wid = WorkspaceId::new("bridge-order-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let config = || test_context_config(200_000, ContextLimits::default());
    let actor = SessionActorHandle::spawn(
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
            .with_store(store.clone())
            .with_workspace(wid, root)
            .with_context_config(config()),
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();

    let note = |step: &str| LedgerNoteEntry {
        id: format!("bridge-ledger-{step}"),
        kind: "progress".into(),
        task_key: Some("task".into()),
        status: Some("active".into()),
        evidence_seq: None,
        content: json!({"text":"Progress", "status":"in_progress", "next_step":step}).to_string(),
        is_pinned: false,
    };
    let (first, second, third) = (note("step-z"), note("step-a"), note("step-m"));
    actor.record_note(first.clone()).await.unwrap();
    actor.record_note(second.clone()).await.unwrap();
    actor.submit_turn(TurnRequest::new("seal checkpoint")).await.unwrap();
    let sealed = reconstruct_session_context_from_events(&store, &sid).unwrap();
    assert!(sealed.active_checkpoint_id.is_some());
    assert_eq!(sealed.tower_state.notes, [first.clone(), second.clone()]);

    actor.record_note(third.clone()).await.unwrap();
    let live = actor.context_snapshot().await.unwrap().tower_state;
    actor.shutdown().await.unwrap();
    let replayed = reconstruct_session_context_from_events(&store, &sid).unwrap().tower_state;
    assert_eq!(replayed.notes, [first, second, third]);
    assert_eq!(live.notes, replayed.notes);

    let render = |state| {
        TowerEngine::from_snapshot(config(), state).rebuild_sealed_layer3(&HarnessFeatures::default(), &[]).tier1_text
    };
    let before = render(sealed.tower_state);
    assert!(before.contains("step-a") && !before.contains("step-z"));
    let after = render(replayed);
    assert!(after.contains("step-m") && !after.contains("step-a") && !after.contains("step-z"));
    assert_eq!(after, render(live));
}
