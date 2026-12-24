//! The squash a user asks for with session.compact.

use std::fs;
use std::sync::Arc;

use harness_context::SquashOutcome;
use harness_runtime::{
    reconstruct_session_context_from_events, ActorCompactRequest, ActorRevertRequest, ContextRevertMode, RevertTarget,
    SessionActorConfig, SessionActorHandle, ToolExecResult, TurnRequest, WindowUsageSource,
};
use harness_types::events::{PinTargetKind, PreflightCompileStatus};
use harness_types::features::ContextLimits;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{CallId, HarnessFeatures, ModelEvent, RejectionCode, RequestCapabilities, SessionId, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::files::record_disk_and_store_write;
use crate::support::scripted::{usage_step, RecordingBackend, ScriptedStep, ScriptedToolRunner};
use crate::support::{open_store_with_session, stored_config};

#[tokio::test]
async fn manual_compact_respects_real_writes_and_preflight_status() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-manual-compact-gate".to_string());
    let workspace_id = WorkspaceId("ws-manual-compact-gate".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 1 readonly".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 2 edited".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 3 readonly follow-up".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            // Turn 4: preflight failed
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId("c-fail".to_string()),
                        name: "apply_patch".to_string(),
                        input: json!({}),
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 4 compile failed".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![ToolExecResult {
        images: Vec::new(),
        output: "compile failed".to_string(),
        is_error: false,
        applied_file_changes: 1,
        squash_requested: false,
        tracked_op_succeeded: true,
        preflight_status: Some(PreflightCompileStatus::Failed),
        slump_signal: None,
        slump_outcomes: Vec::new(),
        harness_notes: Vec::new(),
        hot_files: Vec::new(),
    }]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // 1. 只读后手动 compact -> 必须返回 ReadonlyTxNoAutoSquash
    handle.submit_turn(TurnRequest::new("Readonly exploration")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    let ro_compact = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp1.clone()),
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    match ro_compact.squash_outcome.unwrap() {
        SquashOutcome::Rejected(rej) => assert_eq!(rej.code, RejectionCode::ReadonlyTxNoAutoSquash),
        other => panic!("expected ReadonlyTxNoAutoSquash, got {:?}", other),
    }

    // 2. 多回合微事务（Turn 2 真实 applied 写入 + Turn 3 只读）-> 手动 compact 允许执行！
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src.rs",
        "create",
        None,
        Some(b"fn ok() {}"),
        1,
        true,
    );
    handle.submit_turn(TurnRequest::new("Write src.rs")).await.unwrap();
    handle.submit_turn(TurnRequest::new("Verify src.rs")).await.unwrap();
    let ok_compact = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp1),
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert!(matches!(ok_compact.squash_outcome, Some(SquashOutcome::Executed { .. })));

    // 3. 预检失败后手动 compact（即使显式请求 explicit_squash_requested = true）-> 必须返回 PreflightFailedNoSquash！
    let cp_post_squash = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    handle.submit_turn(TurnRequest::new("Break build")).await.unwrap();
    let fail_compact = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp_post_squash),
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    match fail_compact.squash_outcome.unwrap() {
        SquashOutcome::Rejected(rej) => assert_eq!(rej.code, RejectionCode::PreflightFailedNoSquash),
        other => panic!("expected PreflightFailedNoSquash, got {:?}", other),
    }

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_squash_preserves_layer3_and_prefix_within_epoch_and_matches_store() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-squash-epoch".to_string());
    let workspace_id = WorkspaceId("ws-squash-epoch".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    let baseline = handle.submit_turn(TurnRequest::new("Pinned baseline")).await.unwrap();
    let snap1 = handle.context_snapshot().await.unwrap();
    let cp1 = snap1.active_checkpoint_id.clone().unwrap();
    handle.toggle_pin(PinTargetKind::Message, snap1.window_messages[0].id.0.clone(), true).await.unwrap();

    let snap_before = handle.context_snapshot().await.unwrap();

    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "f.rs",
        "create",
        None,
        Some(b"pub fn f() {}"),
        1,
        true,
    );
    handle.submit_turn(TurnRequest::new("Modify f.rs")).await.unwrap();

    let compact_out = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp1.clone()),
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    assert!(matches!(compact_out.squash_outcome, Some(SquashOutcome::Executed { .. })));

    let snap_after = handle.context_snapshot().await.unwrap();

    assert_eq!(snap_after.epoch_no, snap_before.epoch_no);
    assert_eq!(snap_after.tower_state.sealed_layer3_text, snap_before.tower_state.sealed_layer3_text);

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tower_state, snap_after.tower_state);
    let after_squash = handle.submit_turn(TurnRequest::new("Continue after the squash")).await.unwrap();
    assert!(baseline.prefix_blake3.is_some());
    assert_eq!(after_squash.prefix_blake3, baseline.prefix_blake3);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_compact_after_both_revert_and_readonly_probe_rejects_squash() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    fs::write(ws_root.join("target.rs"), b"fn orig() {}").unwrap();
    let session_id = SessionId("sess-both-revert-ro-compact".to_string());
    let workspace_id = WorkspaceId("ws-both-revert-ro-compact".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Baseline".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId("c-w".to_string()),
                        name: "apply_patch".to_string(),
                        input: json!({}),
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Edited target.rs".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Readonly probe".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![ToolExecResult {
        images: Vec::new(),
        output: "applied".to_string(),
        is_error: false,
        applied_file_changes: 1,
        squash_requested: false,
        tracked_op_succeeded: true,
        preflight_status: Some(PreflightCompileStatus::Passed),
        slump_signal: None,
        slump_outcomes: Vec::new(),
        harness_notes: Vec::new(),
        hot_files: Vec::new(),
    }]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Turn 0: 基线 cp0
    handle.submit_turn(TurnRequest::new("Turn 0 baseline")).await.unwrap();
    let cp0 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // Turn 1: 真实文件写入（磁盘 + file_change applied + checkpoint.has_applied_writes=true）
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "target.rs",
        "replace",
        Some(b"fn orig() {}"),
        Some(b"fn changed() {}"),
        1,
        true,
    );
    handle.submit_turn(TurnRequest::new("Modify target.rs")).await.unwrap();
    assert_eq!(fs::read(ws_root.join("target.rs")).unwrap(), b"fn changed() {}");

    // Both 撤销回 cp0：文件回到 fn orig() {}，file_change 标为 restored
    handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp0.clone()),
            mode: RevertMode::Both,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert_eq!(fs::read(ws_root.join("target.rs")).unwrap(), b"fn orig() {}");

    // Turn 2: 只读探查
    handle.submit_turn(TurnRequest::new("Readonly probe after revert")).await.unwrap();

    // 手动 compact（无论是默认 basis 还是显式传 cp0）都不能折叠！
    let out_default = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    match out_default.squash_outcome.unwrap() {
        SquashOutcome::Rejected(rej) => assert_eq!(rej.code, RejectionCode::ReadonlyTxNoAutoSquash),
        other => panic!("expected ReadonlyTxNoAutoSquash with default basis, got {:?}", other),
    }

    let out_cp0 = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp0),
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    match out_cp0.squash_outcome.unwrap() {
        SquashOutcome::Rejected(rej) => assert_eq!(rej.code, RejectionCode::ReadonlyTxNoAutoSquash),
        other => panic!("expected ReadonlyTxNoAutoSquash with cp0 basis, got {:?}", other),
    }

    handle.shutdown().await.unwrap();

    // 无 Store 路径同样不得受撤销分支 checkpoint 污染
    let mem_backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "T0".into() },
                    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId("c-m".into()),
                        name: "apply_patch".into(),
                        input: json!({}),
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "T1".into() },
                    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "T2 ro".into() },
                    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let mem_tools = Arc::new(ScriptedToolRunner::new(vec![ToolExecResult {
        images: Vec::new(),
        output: "applied".into(),
        is_error: false,
        applied_file_changes: 1,
        squash_requested: false,
        tracked_op_succeeded: true,
        preflight_status: Some(PreflightCompileStatus::Passed),
        slump_signal: None,
        slump_outcomes: Vec::new(),
        harness_notes: Vec::new(),
        hot_files: Vec::new(),
    }]));
    let mem_sid = SessionId("sess-mem-revert-compact".to_string());
    let mem_cfg = stored_config(mem_sid.clone(), HarnessFeatures::default(), one_provider_router(&mem_sid))
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let mem_handle = SessionActorHandle::spawn(mem_cfg, mem_backend, mem_tools).unwrap();
    mem_handle.submit_turn(TurnRequest::new("T0")).await.unwrap();
    let mem_cp0 = mem_handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    mem_handle.submit_turn(TurnRequest::new("T1 write")).await.unwrap();
    mem_handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(mem_cp0.clone()),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    mem_handle.submit_turn(TurnRequest::new("T2 ro")).await.unwrap();
    let mem_compact = mem_handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(mem_cp0),
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    match mem_compact.squash_outcome.unwrap() {
        SquashOutcome::Rejected(rej) => assert_eq!(rej.code, RejectionCode::ReadonlyTxNoAutoSquash),
        other => panic!("expected ReadonlyTxNoAutoSquash in memory mode, got {:?}", other),
    }
    mem_handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_squash_clears_canonical_usage_and_matches_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-squash-usage-parity".to_string());
    let workspace_id = WorkspaceId("ws-squash-usage-parity".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    // 两个回合都回报规范输入用量 30_000（10k 未命中 + 15k cache_read + 5k cache_write），约 30%。
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![usage_step("Turn 1 cached response"), usage_step("Turn 2 cached response")],
    ));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(100_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    handle.submit_turn(TurnRequest::new("Turn 1 canonical usage")).await.unwrap();
    let snap_before = handle.context_snapshot().await.unwrap();
    assert_eq!(snap_before.window_usage_source, WindowUsageSource::ReportedCanonical);
    assert_eq!(snap_before.effective_window_tokens, 30_000);
    let cp1 = snap_before.active_checkpoint_id.clone().unwrap();

    // 手动 Squash 需要微事务内存在真实 applied 写入，否则会被判定为只读事务。
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "usage.rs",
        "create",
        None,
        Some(b"fn usage() {}"),
        1,
        true,
    );
    handle.submit_turn(TurnRequest::new("Turn 2 with applied write")).await.unwrap();
    let snap_pre_squash = handle.context_snapshot().await.unwrap();
    assert_eq!(
        snap_pre_squash.window_usage_source,
        WindowUsageSource::ReportedCanonical,
        "precondition: the live actor still holds the canonical usage before the squash"
    );
    assert_eq!(snap_pre_squash.effective_window_tokens, 30_000);

    let compact = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp1),
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    assert!(
        matches!(compact.squash_outcome, Some(SquashOutcome::Executed { .. })),
        "manual squash must execute, got {:?}",
        compact.squash_outcome
    );

    let online = handle.context_snapshot().await.unwrap();
    assert!(
        online.last_canonical_input_usage.is_none(),
        "post-squash the stale canonical usage must be cleared online"
    );
    assert_eq!(online.window_usage_source, WindowUsageSource::LocalEstimated);
    handle.shutdown().await.unwrap();

    // 重启重放：三要素必须与在线快照完全一致
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert!(reconstructed.last_canonical_input_usage.is_none());

    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(test_context_config(100_000, ContextLimits::default()))
            .with_reconstructed_context(reconstructed);
    let handle2 = SessionActorHandle::spawn(
        cfg2,
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let restarted = handle2.context_snapshot().await.unwrap();
    assert_eq!(restarted.last_canonical_input_usage, online.last_canonical_input_usage);
    assert_eq!(restarted.window_usage_source, online.window_usage_source);
    assert_eq!(restarted.effective_window_tokens, online.effective_window_tokens);
    handle2.shutdown().await.unwrap();
}
