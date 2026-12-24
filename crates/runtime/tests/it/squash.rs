//! The automatic squash after a read-only exploration.

use std::fs;
use std::sync::Arc;

use harness_context::{
    assemble_rewind_squash, HandoffAction, PreflightGateStatus, RewindSquashInput, SquashOutcome, SquashedFileDiff,
};
use harness_runtime::{
    evaluate_idle_squash_policy, reconstruct_session_context_from_events, ActorCompactRequest, FakeBackend,
    FakeStepScript, FakeToolRunner, IdleSquashContext, SessionActorConfig, SessionActorHandle, SquashDecision,
    SquashSkipReason, ToolExecResult, TurnRequest,
};
use harness_store::Store;
use harness_types::events::{PreflightCompileStatus, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::message::Block;
use harness_types::rpc::CompactMode;
use harness_types::{
    CallId, CheckpointId, HarnessFeatures, MessageId, ModelEvent, Provenance, ProviderError, RejectionCode,
    RequestCapabilities, Role, SessionId, Tier, TokenUsage, WorkspaceId,
};
use serde_json::json;
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::messages::mk_msg;
use crate::support::scripted::{spawn_actor, RecordingBackend, ScriptedStep, ScriptedToolRunner};
use crate::support::{open_store_with_session, stored_config};

// 连续省略目标的 Claude 挤压复用第一个已封口的原生基点。
#[tokio::test]
async fn w17_r1_consecutive_implicit_claude_squash_reuses_sealed_basis() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("r1-native");
    let wid = WorkspaceId::new("r1-native-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(RecordingBackend::new(caps, vec![]));
    let config = || {
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
            .with_store(store.clone())
            .with_workspace(wid.clone(), root.clone())
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
    };
    let key = format!("backend_anchor:{}:{}-run-1", sid.as_str(), sid.as_str());
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES (?1,?2)",
                (key, json!({"anchor":"native-safe"}).to_string()),
            )?;
            Ok(())
        })
        .unwrap();
    let handle =
        SessionActorHandle::spawn(config(), backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    handle.submit_turn(TurnRequest::new("native seed")).await.unwrap();
    handle.shutdown().await.unwrap();
    let mut state = reconstruct_session_context_from_events(&store, &sid).unwrap();
    let cp = state.active_checkpoint_id.clone().unwrap();
    state.tx_start_checkpoint_id = Some(cp.clone());
    state.checkpoints.iter_mut().find(|c| c.checkpoint_id == cp).unwrap().is_tx_start = true;
    let handle = SessionActorHandle::spawn(
        config().with_reconstructed_context(state),
        backend.clone(),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let basis = harness_runtime::rewind::sealed_checkpoint_native_ref(&store, sid.as_str(), cp.as_str()).unwrap();
    assert_eq!(basis.0, "native-safe");
    let sealed = state_seal_seq(&store, &sid, cp.as_str());
    assert_eq!(basis.1, sealed);
    handle.submit_turn(TurnRequest::new("native delta")).await.unwrap();
    let first = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: None,
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    assert!(matches!(first.squash_outcome, Some(SquashOutcome::Executed { .. })));
    let first_cp = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    assert!(first_cp.as_str().starts_with("ckpt-squash"));
    assert!(state_seal_seq(&store, &sid, first_cp.as_str()) > sealed);
    assert_eq!(
        harness_runtime::rewind::sealed_checkpoint_native_ref(&store, sid.as_str(), first_cp.as_str()),
        Some(basis.clone())
    );
    assert!(harness_runtime::rewind::sealed_checkpoint_native_ref(&store, "other-session", first_cp.as_str()).is_none());
    let state = reconstruct_session_context_from_events(&store, &sid).unwrap();
    assert!(state
        .window_messages
        .iter()
        .any(|m| m.seq > sealed && m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. }))));
    let second = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: None,
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    assert!(matches!(second.squash_outcome, Some(SquashOutcome::Executed { .. })));
    let second_cp = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    assert_ne!(first_cp, second_cp);
    assert_eq!(
        harness_runtime::rewind::sealed_checkpoint_native_ref(&store, sid.as_str(), second_cp.as_str()),
        Some(basis)
    );
    handle.shutdown().await.unwrap();

    let mut state = reconstruct_session_context_from_events(&store, &sid).unwrap();
    state.tx_start_checkpoint_id = Some(second_cp.clone());
    state.checkpoints.iter_mut().find(|c| c.checkpoint_id == second_cp).unwrap().is_tx_start = true;
    let handle = SessionActorHandle::spawn(
        config().with_reconstructed_context(state),
        backend,
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let auto = handle.submit_turn(TurnRequest::new("new exploration").with_explicit_squash(true)).await.unwrap();
    assert!(auto.squash_triggered);
    assert!(matches!(auto.squash_outcome, Some(SquashOutcome::Executed { .. })));
    let handoff = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert!(handoff.handoff_result.is_some());
    assert!(harness_runtime::rewind::sealed_checkpoint_native_ref(&store, sid.as_str(), second_cp.as_str()).is_none());
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

// A real native handoff is committed while the actor is running. Only the provider stream
// is faked: the fixture writes the same per-run anchor observation as the Claude adapter.
async fn run_post_handoff_squash(fresh_anchor: bool) {
    run_post_handoff_squash_at_boundary(fresh_anchor, !fresh_anchor).await;
}

async fn run_post_handoff_squash_at_boundary(fresh_anchor: bool, explicit: bool) {
    use harness_runtime::rewind::{sealed_checkpoint_native_ref, NativeHandoffCommit};
    use harness_runtime::{FakeBackend, FakeStepScript};
    use tokio::sync::Notify;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("post-handoff");
    let wid = WorkspaceId::new("ws-handoff");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let record_anchor = |run: &str, anchor: &str| {
        let key = format!("backend_anchor:{sid}:{run}");
        let value = json!({ "anchor": anchor }).to_string();
        store
            .write_with(move |db, _| {
                db.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES (?1,?2)", (key, value))?;
                Ok(())
            })
            .unwrap();
    };

    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(FakeBackend::new(caps));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let thinking = |text: &str| {
        let mut script = FakeStepScript::text("reply");
        script.events.insert(0, Ok(ModelEvent::ReasoningDelta { text: text.into() }));
        script
    };
    let heavy = "exploration ".repeat(3_000);
    backend.push_scripts([
        FakeStepScript::text("old native turn"),
        thinking(if fresh_anchor { "reorientation" } else { &heavy }).with_barriers(started.clone(), release.clone()),
        thinking(&heavy),
    ]);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    record_anchor("post-handoff-run-1", "old-uuid");
    handle.submit_turn(TurnRequest::new("first")).await.unwrap();
    let old = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    assert_eq!(sealed_checkpoint_native_ref(&store, sid.as_str(), old.as_str()).unwrap().0, "old-uuid");

    let run = "post-handoff-run-2";
    let listener = started.notified();
    let mut request = TurnRequest::new("switch windows").with_explicit_squash(explicit);
    if !fresh_anchor && !explicit {
        // A completed background job with applied writes qualifies for
        // automatic squash even without an explicit model request.
        request.job_notification_meta = Some(json!({"kind":"job.bridge", "applied_file_changes":1}));
    }
    let turn = handle.submit_turn_channel(request).await.unwrap();
    listener.await;
    record_anchor(run, "old-last-uuid");
    let preview = handle.bridge_handoff(run.into(), None, None).await.unwrap();
    let epoch = preview["epoch_id"].as_str().unwrap().to_owned();
    handle
        .bridge_handoff(
            run.into(),
            Some(epoch),
            Some(NativeHandoffCommit {
                backend_kind: "claude-bridge".into(),
                run_id: run.into(),
                old_ref: "old-session".into(),
                new_ref: "new-session".into(),
                token: "proposal".into(),
                input_tokens: 10_000,
                forced: false,
                system_prompt: None,
                first_sdk_request: None,
            }),
        )
        .await
        .unwrap();
    let boundary = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    assert!(boundary.as_str().starts_with("ckpt-handoff-"));
    assert!(sealed_checkpoint_native_ref(&store, sid.as_str(), old.as_str()).is_none());
    assert!(sealed_checkpoint_native_ref(&store, sid.as_str(), boundary.as_str()).is_none());
    if fresh_anchor {
        record_anchor(run, "new-uuid");
    }
    release.notify_one();
    let switched = turn.await.unwrap().unwrap();
    assert_eq!(switched.status, RunStatus::Succeeded);
    if !fresh_anchor && !explicit {
        assert!(switched.squash_triggered);
        assert!(matches!(switched.squash_outcome, Some(SquashOutcome::NoActiveTransaction)));
        assert!(!switched.events.iter().any(|e| matches!(e, harness_types::events::PersistentEvent::ProviderWarning {
            code, .. } if code == "REWIND_SQUASH_SKIPPED")));
    } else if !fresh_anchor {
        assert!(
            switched.events.iter().any(|e| matches!(e, harness_types::events::PersistentEvent::ProviderWarning {
            code, .. } if code == "REWIND_SQUASH_SKIPPED")),
            "no safe cut in the first post-switch turn"
        );
    }
    let first_new = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    let out = handle.submit_turn(TurnRequest::new("finish exploration").with_explicit_squash(true)).await.unwrap();
    assert!(out.squash_triggered);
    // Manual targeting is exact; the automatic narrower cut is not a substitute for this checkpoint.
    let manual = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(boundary),
            explicit_squash_requested: true,
        })
        .await
        .unwrap_err();
    assert!(manual.to_string().contains("UNSAFE_REWIND_ANCHOR"), "{manual}");
    let activated = store
        .read_with(|db| {
            Ok(db.query_row(
                "SELECT COUNT(*) FROM event WHERE stream_id=?1 AND type='context.activated'
         AND json_extract(payload_json,'$.reason')='rewind_squash'",
                [sid.as_str()],
                |r| r.get::<_, u64>(0),
            )?)
        })
        .unwrap();
    if fresh_anchor {
        assert!(
            matches!(&out.squash_outcome, Some(SquashOutcome::Executed {
            command: harness_types::BackendCommand::RewindTo { checkpoint_id, backend_checkpoint_ref: Some(anchor), .. }, ..
        }) if checkpoint_id == &first_new && anchor == "new-uuid"),
            "{:?}",
            out.squash_outcome
        );
        assert_eq!(activated, 1);
    } else {
        assert!(
            sealed_checkpoint_native_ref(&store, sid.as_str(), first_new.as_str()).is_none(),
            "a turn sealed after handoff must not carry the old half's anchor"
        );
        assert_eq!(activated, 0, "never substitute an old UUID when the new window has none");
    }
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn automatic_squash_after_native_handoff_does_not_warn_about_expected_missing_anchor() {
    run_post_handoff_squash_at_boundary(false, false).await;
}

#[tokio::test]
async fn automatic_squash_after_native_handoff_uses_first_new_window_boundary() {
    run_post_handoff_squash(true).await;
}

#[tokio::test]
async fn automatic_squash_after_native_handoff_without_fresh_anchor_keeps_history() {
    run_post_handoff_squash(false).await;
}

fn state_seal_seq(store: &Store, sid: &SessionId, checkpoint: &str) -> u64 {
    store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT seq FROM event WHERE stream_id=?1 AND type='checkpoint.sealed'
         AND json_extract(payload_json,'$.checkpoint_id')=?2",
                (sid.as_str(), checkpoint),
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

// A boundary with no deliverable native anchor must not activate a squash.
#[tokio::test]
async fn automatic_claude_squash_skips_a_boundary_without_native_anchor() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("auto-anchorless");
    let wid = WorkspaceId::new("auto-anchorless-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(RecordingBackend::new(caps, vec![]));
    let config = || {
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
            .with_store(store.clone())
            .with_workspace(wid.clone(), root.clone())
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
    };
    let handle =
        SessionActorHandle::spawn(config(), backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    handle.submit_turn(TurnRequest::new("seed without native anchor")).await.unwrap();
    handle.shutdown().await.unwrap();
    let mut state = reconstruct_session_context_from_events(&store, &sid).unwrap();
    let cp = state.active_checkpoint_id.clone().unwrap();
    state.tx_start_checkpoint_id = Some(cp.clone());
    state.checkpoints.iter_mut().find(|c| c.checkpoint_id == cp).unwrap().is_tx_start = true;
    let handle = SessionActorHandle::spawn(
        config().with_reconstructed_context(state),
        backend.clone(),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let out = handle.submit_turn(TurnRequest::new("explore").with_explicit_squash(true)).await.unwrap();
    assert!(out.squash_triggered, "the turn must reach the squash step");
    assert!(out.events.iter().any(|event| matches!(event, harness_types::events::PersistentEvent::ProviderWarning { code, .. } if code == "REWIND_SQUASH_SKIPPED")));
    assert!(matches!(out.squash_outcome, Some(SquashOutcome::NoActiveTransaction)), "{:?}", out.squash_outcome);
    let activated=store.read_with(|c|Ok(c.query_row("SELECT COUNT(*) FROM event WHERE stream_id=?1 AND type='context.activated' AND json_extract(payload_json,'$.reason')='rewind_squash'",[sid.as_str()],|r|r.get::<_,u64>(0))?)).unwrap();
    assert_eq!(activated, 0);
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn readonly_exploration_turn_does_not_auto_squash_and_preflight_failure_blocks_squash() {
    let session_id = SessionId("sess-readonly".to_string());
    let ctx_cfg = test_context_config(100_000, ContextLimits::default());

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(100_000),
        vec![
            // Turn 1: readonly tool call -> finish
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId("c-ro-1".to_string()),
                        name: "grep_search".to_string(),
                        input: json!({"pattern": "SessionActor"}),
                    },
                    ModelEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: 6_000,
                            output_tokens: 1_000,
                            cache_read_tokens: 45_000,
                            cache_write_tokens: 0,
                            reasoning_tokens: None,
                            cache_write_known: true,
                            cache_write_5m_tokens: None,
                            cache_write_1h_tokens: None,
                            cache_write_30m_tokens: None,
                            cache_write_12h_tokens: None,
                            quota_bucket_id: None,
                        },
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Found SessionActor definitions (readonly).".to_string() },
                    ModelEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: 2_500,
                            output_tokens: 500,
                            cache_read_tokens: 50_000,
                            cache_write_tokens: 0,
                            reasoning_tokens: None,
                            cache_write_known: true,
                            cache_write_5m_tokens: None,
                            cache_write_1h_tokens: None,
                            cache_write_30m_tokens: None,
                            cache_write_12h_tokens: None,
                            quota_bucket_id: None,
                        },
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            // Turn 2: write tool call with PreflightCompileStatus::Failed
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId("c-wr-1".to_string()),
                        name: "apply_patch".to_string(),
                        input: json!({"file": "src/lib.rs"}),
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Applied patch, compile failed preflight.".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));

    let tools = Arc::new(ScriptedToolRunner::new(vec![
        ToolExecResult::ok_readonly("match at actor.rs:1"),
        ToolExecResult {
            images: Vec::new(),
            output: "patched src/lib.rs with syntax error".to_string(),
            is_error: false,
            applied_file_changes: 1,
            squash_requested: true,
            tracked_op_succeeded: true,
            preflight_status: Some(PreflightCompileStatus::Failed),
            slump_signal: None,
            slump_outcomes: Vec::new(),
            harness_notes: Vec::new(),
            hot_files: Vec::new(),
        },
    ]));

    let handle = SessionActorHandle::spawn(
        stored_config(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_context_config(ctx_cfg),
        backend,
        tools,
    )
    .unwrap();

    // 1. 只读探查回合（无写入且无 squash_transaction=true）：严禁自动 Squash，保留热缓存与前缀！
    let ro_out = handle.submit_turn(TurnRequest::new("Explore SessionActor safely")).await.unwrap();
    assert_eq!(ro_out.status, RunStatus::Succeeded);
    assert!(!ro_out.squash_triggered);
    assert!(ro_out.hot_cache_preserved);
    assert!(
        ro_out.rejections.iter().any(|r| r.code == RejectionCode::ReadonlyTxNoAutoSquash),
        "readonly exploration turn should surface READONLY_TX_NO_AUTO_SQUASH"
    );
    // 用量达到 52.5% -> 应产出 Hint 提示，不强制换窗
    assert_eq!(ro_out.handoff_decision.as_ref().map(|d| d.action), Some(HandoffAction::Hint));

    // 2. 有写入但批次预检失败：同样拒绝 Squash 并保留热缓存（PREFLIGHT_FAILED_NO_SQUASH）
    let pf_out = handle.submit_turn(TurnRequest::new("Edit code with compile error")).await.unwrap();
    assert!(!pf_out.squash_triggered);
    assert!(pf_out.hot_cache_preserved);
    assert!(
        pf_out.rejections.iter().any(|r| r.code == RejectionCode::PreflightFailedNoSquash),
        "preflight failure must emit PREFLIGHT_FAILED_NO_SQUASH"
    );
    assert_eq!(ro_out.prefix_blake3, pf_out.prefix_blake3, "prefix_blake3 stays stable when squash is blocked");

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn anchorless_cancellation_does_not_replace_tx_start_for_default_rewind_squash() {
    use harness_runtime::{FakeBackend, FakeStepScript};
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let sid = SessionId::new("cancelled-native-anchor");
    let wid = WorkspaceId::new("cancelled-native-anchor-ws");
    let store = open_store_with_session(tmp.path(), &ws_root, &sid, &wid);
    let anchor_key = format!("backend_anchor:{sid}:{sid}-run-1");
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES (?1,?2)",
                (anchor_key, json!({"anchor": "native-safe"}).to_string()),
            )?;
            Ok(())
        })
        .unwrap();
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(FakeBackend::new(caps));
    backend.push_scripts([
        FakeStepScript::text("seed reply"),
        FakeStepScript::error(ProviderError::Cancelled),
        FakeStepScript::error(ProviderError::Cancelled),
        FakeStepScript {
            events: vec![Ok(ModelEvent::ReasoningDelta { text: "exploration ".repeat(3_000) })],
            ..FakeStepScript::text("unused")
        },
    ]);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(wid, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    handle.submit_turn(TurnRequest::new("seed")).await.unwrap();
    let seed = handle.context_snapshot().await.unwrap();
    assert_eq!(seed.checkpoints.last().unwrap().backend_checkpoint_ref.as_deref(), Some("native-safe"));
    assert!(seed.tx_start_checkpoint_id.is_none());
    for _ in 0..2 {
        assert_eq!(handle.submit_turn(TurnRequest::new("cancel me")).await.unwrap().status, RunStatus::Cancelled);
    }
    let cancelled = handle.context_snapshot().await.unwrap();
    assert_ne!(cancelled.active_checkpoint_id, seed.active_checkpoint_id);
    assert!(cancelled.checkpoints.last().unwrap().backend_checkpoint_ref.is_none());
    assert_eq!(handle.submit_turn(TurnRequest::new("explore")).await.unwrap().status, RunStatus::Succeeded);
    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(online.tx_start_checkpoint_id, seed.active_checkpoint_id);
    assert_eq!(
        reconstruct_session_context_from_events(&store, &sid).unwrap().tx_start_checkpoint_id,
        online.tx_start_checkpoint_id
    );
    let compact = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: None,
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    assert!(matches!(compact.squash_outcome, Some(SquashOutcome::Executed { .. })));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn api_squash_boundary_stays_at_cancelled_checkpoint_so_its_input_survives() {
    use harness_runtime::{FakeBackend, FakeStepScript};
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let sid = SessionId::new("cancelled-api-boundary");
    let wid = WorkspaceId::new("cancelled-api-boundary-ws");
    let store = open_store_with_session(tmp.path(), &ws_root, &sid, &wid);
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)));
    backend.push_scripts([
        FakeStepScript::text("seed reply"),
        FakeStepScript::error(ProviderError::Cancelled),
        FakeStepScript {
            events: vec![Ok(ModelEvent::ReasoningDelta { text: "exploration ".repeat(3_000) })],
            ..FakeStepScript::text("unused")
        },
    ]);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(wid, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    handle.submit_turn(TurnRequest::new("seed")).await.unwrap();
    handle.submit_turn(TurnRequest::new("cancel me")).await.unwrap();
    let cancelled = handle.context_snapshot().await.unwrap();
    handle.submit_turn(TurnRequest::new("explore")).await.unwrap();
    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(online.tx_start_checkpoint_id, cancelled.active_checkpoint_id);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn exploration_crossing_threshold_binds_pre_exploration_checkpoint_as_tx_start() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-tx-start-prior".to_string());
    let workspace_id = WorkspaceId("ws-tx-start-prior".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let big_tool_output = "explore-chunk ".repeat(1_200); // > 2,500 exploration tokens
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            // Turn 1: baseline (cp1)
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Baseline ready.".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            // Turn 2: heavy exploration > 2500 tokens (cp2)
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId("c-explore".to_string()),
                        name: "grep_search".to_string(),
                        input: json!({"pattern": "anchor"}),
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Finished exploring.".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![ToolExecResult::ok_readonly(big_tool_output)]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    assert!(handle.context_snapshot().await.unwrap().tx_start_checkpoint_id.is_none());

    handle.submit_turn(TurnRequest::new("Heavy exploration")).await.unwrap();
    let snap2 = handle.context_snapshot().await.unwrap();
    assert_eq!(
        snap2.tx_start_checkpoint_id,
        Some(cp1.clone()),
        "crossing 2500 exploration tokens must bind pre-exploration checkpoint cp1"
    );
    assert_ne!(snap2.active_checkpoint_id, Some(cp1.clone()));
    handle.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tx_start_checkpoint_id, Some(cp1));
}

#[tokio::test]
async fn readonly_turn_skips_squash_and_preserves_hot_cache() {
    let backend = Arc::new(FakeBackend::default());
    let tools = Arc::new(FakeToolRunner::new());

    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (CallId("r1".to_string()), "h.read".to_string(), json!({"path": "src/main.rs"})),
            (CallId("r2".to_string()), "h.grep".to_string(), json!({"pattern": "TierRouter"})),
        ]),
        FakeStepScript::text("read summary"),
    ]);

    let actor = spawn_actor(Tier::Med, HarnessFeatures::ultra_saver(), Arc::clone(&backend), Arc::clone(&tools));

    let outcome = actor.submit_turn(TurnRequest::new("inspect codebase")).await.expect("readonly turn");

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.applied_file_changes, 0);
    assert!(!outcome.squash_triggered);
    assert!(outcome.hot_cache_preserved);
    assert!(matches!(
        outcome.squash_decision,
        SquashDecision::Skip { reason: SquashSkipReason::ReadonlyTxNoAutoSquash, keep_hot_cache: true, .. }
    ));
    assert!(outcome.rejections.iter().any(|r| r.code == RejectionCode::ReadonlyTxNoAutoSquash));

    // 对比：存在 applied 写入且 preflight 通过时允许 Squash；preflight 失败时禁止 Squash 且保留热缓存。
    let pass_decision = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        has_tx_start_checkpoint: true,
        applied_file_changes: 1,
        explicit_squash_requested: false,
        preflight_status: Some(PreflightCompileStatus::Passed),
    });
    assert!(pass_decision.should_squash());
    assert!(!pass_decision.keep_hot_cache());

    let fail_decision = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        has_tx_start_checkpoint: true,
        applied_file_changes: 1,
        explicit_squash_requested: true,
        preflight_status: Some(PreflightCompileStatus::Failed),
    });
    assert!(!fail_decision.should_squash());
    assert!(fail_decision.keep_hot_cache());
    assert!(matches!(fail_decision, SquashDecision::Skip { reason: SquashSkipReason::PreflightFailedNoSquash, .. }));

    // agy-bridge 不支持 Rewind-Squash，应跳过并保持热缓存。
    let agy_decision = evaluate_idle_squash_policy(&IdleSquashContext {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::agy_cli(),
        has_tx_start_checkpoint: true,
        applied_file_changes: 2,
        explicit_squash_requested: true,
        preflight_status: Some(PreflightCompileStatus::Passed),
    });
    assert!(!agy_decision.should_squash());
    assert!(agy_decision.keep_hot_cache());

    actor.shutdown().await.expect("shutdown");
}

#[test]
fn rewind_squash_parses_unified_diff_and_preserves_frozen_prefix_reasoning_and_rejects_zero_seq() {
    let prefix_msg = mk_msg(
        "m-prefix",
        10,
        Role::Assistant,
        Provenance::CoreSynthetic,
        vec![
            Block::Reasoning {
                text: "frozen prefix thinking MUST stay intact".into(),
                signature: Some("sig-prefix".into()),
            },
            Block::Text { text: "prefix answer".into() },
        ],
    );
    let interval_msg = mk_msg(
        "m-interval",
        12,
        Role::Assistant,
        Provenance::CoreSynthetic,
        vec![
            Block::Reasoning { text: "interval thinking".into(), signature: None },
            Block::Text { text: "interval answer".into() },
        ],
    );
    let mut pinned_interval = interval_msg.clone();
    pinned_interval.is_pinned = true;

    let input = RewindSquashInput {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId::new("cp-10")),
        tx_start_through_seq: 10,
        tx_start_native_ref: None,
        from_seq: 11,
        through_seq: 12,
        has_applied_file_writes: true,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["unified diff test".into()],
        file_diffs: vec![
            SquashedFileDiff {
                path: "src/lib.rs".into(),
                operation: "edit".into(),
                pre_rev_short: "aaaa".into(),
                post_rev_short: "bbbb".into(),
                lines_added: 1,
                lines_removed: 1,
                unified_diff_excerpt: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old_v1\n+mid_v2\n".into(),
            },
            SquashedFileDiff {
                path: "src/lib.rs".into(),
                operation: "edit".into(),
                pre_rev_short: "bbbb".into(),
                post_rev_short: "cccc".into(),
                lines_added: 1,
                lines_removed: 1,
                unified_diff_excerpt: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-mid_v2\n+final_v3\n".into(),
            },
        ],
        window_messages: vec![prefix_msg, pinned_interval],
    };

    match assemble_rewind_squash(&input) {
        SquashOutcome::Executed { summary, rewound_messages, .. } => {
            assert!(
                summary.contains("before: old_v1 | after: final_v3"),
                "split_excerpt must parse standard unified diff across chained edits: {summary}"
            );
            let kept_prefix =
                rewound_messages.iter().find(|m| m.id == MessageId::new("m-prefix")).expect("prefix kept");
            assert!(
                kept_prefix
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::Reasoning { text, .. } if text.contains("frozen prefix thinking"))),
                "frozen is_in_prefix message must NOT have Block::Reasoning stripped"
            );
            let kept_pinned =
                rewound_messages.iter().find(|m| m.id == MessageId::new("m-interval")).expect("pinned interval kept");
            assert!(
                !kept_pinned.blocks.iter().any(|b| matches!(b, Block::Reasoning { .. })),
                "in-interval message may still have Block::Reasoning stripped"
            );
        }
        other => panic!("expected Executed, got {other:?}"),
    }

    // through_seq == 0 edge case must NOT emit squash_seq = 0.
    let mut zero_input = input;
    zero_input.through_seq = 0;
    assert_eq!(assemble_rewind_squash(&zero_input), SquashOutcome::NoActiveTransaction);
}
