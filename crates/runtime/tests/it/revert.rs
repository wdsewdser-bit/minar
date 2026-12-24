//! Taking back the dialogue, the files, or both.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use harness_context::LedgerNoteEntry;
use harness_runtime::{
    execute_store_revert_with_hook, reconstruct_session_context_from_events, ActorCompactRequest, ActorRevertRequest,
    ContextAssemblyConfig, ContextRevertMode, FakeBackend, FakeStepScript, FakeToolRunner, RestoreApplyHook,
    RevertRequest, RevertTarget, SessionActorConfig, SessionActorHandle, TurnRequest,
};
use harness_store::{CompletePreparedFileChangeRequest, CreateSessionRequest, RecordFileChangeRequest};
use harness_types::events::{FileChangePhase, PersistentEvent, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::message::Block;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{
    ChangeId, EventId, HarnessFeatures, ModelEvent, RejectionCode, RequestCapabilities, SessionId, Tier, WorkspaceId,
};
use serde_json::json;
use tempfile::TempDir;

use crate::revert_recovery::recorded_file_phases;
use crate::support::config::{one_provider_router, shared_opus_router, test_context_config};
use crate::support::files::record_disk_and_store_write;
use crate::support::open_store_with_session;
use crate::support::scripted::{RecordingBackend, ScriptedStep, ScriptedToolRunner};

// cpA -> cpB -> both(cpA) -> both(cpB) 必须在副作用前拒绝 / Reject an undone forward file branch before any side effects.
#[tokio::test]
async fn w17_r1_file_revert_then_old_future_checkpoint_is_rejected_atomically() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("r1-files");
    let wid = WorkspaceId::new("r1-files-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(wid.clone(), root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    fs::write(root.join("state.txt"), b"A").unwrap();
    handle.submit_turn(TurnRequest::new("state A")).await.unwrap();
    let cp_a = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    record_disk_and_store_write(&store, &wid, &sid, &root, "state.txt", "replace", Some(b"A"), Some(b"B"), 1, true);
    handle.submit_turn(TurnRequest::new("state B")).await.unwrap();
    let cp_b = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp_a),
            mode: RevertMode::Both,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert_eq!(fs::read(root.join("state.txt")).unwrap(), b"A");
    let before = handle.context_snapshot().await.unwrap();
    let seq = reconstruct_session_context_from_events(&store, &sid).unwrap().last_seq;
    for mode in [RevertMode::Both, RevertMode::FilesOnly] {
        let error = handle
            .revert(ActorRevertRequest {
                target: RevertTarget::Checkpoint(cp_b.clone()),
                mode,
                context_revert_mode: ContextRevertMode::Truncate,
                expected_seq: None,
                operation_id: None,
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("UNREACHABLE_FILE_CHECKPOINT"), "{error}");
        assert_eq!(fs::read(root.join("state.txt")).unwrap(), b"A");
        assert_eq!(
            serde_json::to_value(handle.context_snapshot().await.unwrap()).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        assert_eq!(reconstruct_session_context_from_events(&store, &sid).unwrap().last_seq, seq);
    }
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[test]
fn three_way_revert_context_only_files_only_and_both_preserve_invariants() {
    let tmp = TempDir::new().unwrap();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(assert_three_way_revert(&tmp));
    // Even on assertion failure, Tokio drops its actor before TempDir is dropped.
    drop(rt);
    tmp.close().expect("actor and store released the rewind fixture");
}

async fn assert_three_way_revert(tmp: &TempDir) {
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-three-way".to_string());
    let workspace_id = WorkspaceId("ws-three-way".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    // 初始磁盘基线：alpha.txt = v1，remove_me.txt = keep
    let alpha_path = ws_root.join("src/alpha.txt");
    let remove_path = ws_root.join("src/remove_me.txt");
    let created_path = ws_root.join("src/created_later.txt");
    fs::create_dir_all(alpha_path.parent().unwrap()).unwrap();
    fs::write(&alpha_path, b"alpha-v1\n").unwrap();
    fs::write(&remove_path, b"keep-me\n").unwrap();

    // 大文件 (> 32KiB) 验证非内联外部 blobs 落盘与回退！
    let large_v1 = vec![b'A'; 40 * 1024];
    let large_v2 = vec![b'B'; 40 * 1024];
    let large_path = ws_root.join("src/large.bin");
    fs::write(&large_path, &large_v1).unwrap();

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 1 baseline understood.".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 2 applied workspace modifications.".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 3 after ContextOnly revert.".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let features = HarnessFeatures::default();

    let cfg = SessionActorConfig::new(session_id.clone(), features.clone(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));

    let handle = SessionActorHandle::spawn(cfg, Arc::clone(&backend), tools).unwrap();

    // Turn 1 -> 产生 checkpoint 1
    let t1 = handle.submit_turn(TurnRequest::new("Establish checkpoint 1")).await.unwrap();
    assert_eq!(t1.status, RunStatus::Succeeded);
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.expect("cp1 should exist");

    // Turn 2 期间记录多步 file_change：多次 edit alpha (v1 -> v2 -> v3)、删除 remove_me、创建 created_later、改写 40KB large.bin
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src/alpha.txt",
        "replace",
        Some(b"alpha-v1\n"),
        Some(b"alpha-v2\n"),
        1,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src/alpha.txt",
        "replace",
        Some(b"alpha-v2\n"),
        Some(b"alpha-v3\n"),
        2,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src/remove_me.txt",
        "delete",
        Some(b"keep-me\n"),
        None,
        3,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src/created_later.txt",
        "create",
        None,
        Some(b"new-file-content\n"),
        4,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src/large.bin",
        "replace",
        Some(&large_v1),
        Some(&large_v2),
        5,
        true,
    );

    let t2 = handle.submit_turn(TurnRequest::new("Turn 2 modifies files")).await.unwrap();
    assert_eq!(t2.status, RunStatus::Succeeded);
    let snap_t2 = handle.context_snapshot().await.unwrap();
    let cp2 = snap_t2.active_checkpoint_id.expect("cp2");
    assert_ne!(cp1, cp2);

    // (a) ContextOnly (FoldToSquash)：截断/折叠 Turn 2 对话，但磁盘文件完全不动！
    let rev_ctx = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1.clone()),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::FoldToSquash {
                summary: Some("Squashed abandoned turn 2 exploration".to_string()),
            },
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert!(rev_ctx.rejection.is_none());
    assert!(rev_ctx.file_report.is_none());
    assert!(!rev_ctx.truncated_message_ids.is_empty());
    assert!(rev_ctx.squash_message.is_some());
    // 磁盘仍在 Turn 2 状态（未覆盖）
    assert_eq!(fs::read(&alpha_path).unwrap(), b"alpha-v3\n");
    assert!(!remove_path.exists());
    assert!(created_path.exists());
    assert_eq!(fs::read(&large_path).unwrap(), large_v2);

    // 发 Turn 3：验证模型收到的消息不含 Turn 2 废弃对话，且带 SystemSquash 摘要块
    let t3 = handle.submit_turn(TurnRequest::new("Continue cleanly from cp1")).await.unwrap();
    assert_eq!(t3.status, RunStatus::Succeeded);
    let reqs = backend.requests();
    let last_req = reqs.last().unwrap();
    let has_turn2_user = last_req.messages.iter().any(|m| {
        m.blocks.iter().any(|b| match b {
            Block::Text { text } => text.contains("Turn 2 modifies files"),
            _ => false,
        })
    });
    assert!(!has_turn2_user, "abandoned turn 2 history must not remain");
    let has_squash = last_req.messages.iter().any(|m| {
        m.blocks
            .iter()
            .any(|b| matches!(b, Block::SystemSquash { summary, .. } if summary.contains("Squashed abandoned turn 2")))
    });
    assert!(has_squash, "SystemSquash block should be present after FoldToSquash");

    // (b) FilesOnly：将工作区文件回退到 cp1（多 edit 聚合恢复 v1、重建 remove_me、删除 created_later、恢复 40KB 大文件），保留 Turn 3 对话！
    let msg_count_before_files_revert = handle.context_snapshot().await.unwrap().window_messages.len();
    let rev_files = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1.clone()),
            mode: RevertMode::FilesOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert!(rev_files.rejection.is_none());
    let file_rep = rev_files.file_report.expect("FilesOnly must produce FileRestoreReport");
    assert!(file_rep.all_restored);
    assert!(file_rep.conflicts.is_empty());
    assert_eq!(fs::read(&alpha_path).unwrap(), b"alpha-v1\n");
    assert_eq!(fs::read(&remove_path).unwrap(), b"keep-me\n");
    assert!(!created_path.exists());
    assert_eq!(fs::read(&large_path).unwrap(), large_v1);
    assert_eq!(
        handle.context_snapshot().await.unwrap().window_messages.len(),
        msg_count_before_files_revert,
        "FilesOnly must preserve conversation history"
    );

    // (c) Both：再次写入磁盘变更并推进 Turn 4，然后同步回退到 cp1（Truncate 模式）
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "src/alpha.txt",
        "replace",
        Some(b"alpha-v1\n"),
        Some(b"alpha-v4\n"),
        6,
        true,
    );
    let _t4 = handle.submit_turn(TurnRequest::new("Turn 4 before Both revert")).await.unwrap();
    let rev_both = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1.clone()),
            mode: RevertMode::Both,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert!(rev_both.rejection.is_none());
    assert!(rev_both.squash_message.is_none());
    assert!(rev_both.file_report.unwrap().all_restored);
    assert_eq!(fs::read(&alpha_path).unwrap(), b"alpha-v1\n");

    let snap_after_both = handle.context_snapshot().await.unwrap();
    assert!(
        !snap_after_both.window_messages.iter().any(|m| m.blocks.iter().any(|b| match b {
            Block::Text { text } => text.contains("Turn 4 before Both revert"),
            _ => false,
        })),
        "Both revert must truncate Turn 4 context too"
    );

    handle.shutdown().await.unwrap();
}

// “仅上下文”回退把文件留在磁盘上，它的检查点就得把这些改动算作“已保留”，
// 之后回到这个检查点（或紧接着换窗封存的检查点）时不能再撤掉它们。
// A context-only revert leaves files on disk, so its checkpoint must count those writes as kept.
#[tokio::test]
async fn context_only_revert_checkpoint_keeps_the_files_it_left_on_disk() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("ctx-only-cut");
    let wid = WorkspaceId::new("ctx-only-cut-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
        .with_store(store.clone())
        .with_workspace(wid.clone(), root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let revert = |checkpoint, mode| ActorRevertRequest {
        target: RevertTarget::Checkpoint(checkpoint),
        mode,
        context_revert_mode: ContextRevertMode::Truncate,
        expected_seq: None,
        operation_id: None,
    };
    let path = root.join("state.txt");
    let write = |before: &[u8], after: &[u8], n| {
        record_disk_and_store_write(
            &store,
            &wid,
            &sid,
            &root,
            "state.txt",
            "replace",
            Some(before),
            Some(after),
            n,
            true,
        )
    };
    fs::write(&path, b"A").unwrap();
    handle.submit_turn(TurnRequest::new("state A")).await.unwrap();
    let start = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // 先有一次已经撤销过的改动：新切点不能因此变成“不可达”。
    // An already undone write must not make the new cut unreachable.
    write(b"A", b"X", 1);
    handle.submit_turn(TurnRequest::new("state X")).await.unwrap();
    let undone = handle.revert(revert(start, RevertMode::Both)).await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"A");
    let base = undone.new_checkpoint.unwrap().checkpoint_id;

    write(b"A", b"B", 2);
    handle.submit_turn(TurnRequest::new("state B")).await.unwrap();
    let kept = handle.revert(revert(base, RevertMode::ContextOnly)).await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"B");
    let kept = kept.new_checkpoint.unwrap().checkpoint_id;

    // 换窗检查点沿用内存里的切点。/ A handoff checkpoint inherits the in-memory cut.
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    let handoff = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    assert_ne!(handoff, kept);

    for (target, n) in [(handoff, 3), (kept, 4)] {
        write(b"B", b"C", n);
        handle.submit_turn(TurnRequest::new("state C")).await.unwrap();
        let out = handle.revert(revert(target, RevertMode::Both)).await.unwrap();
        assert!(out.rejection.is_none(), "{:?}", out.rejection);
        assert_eq!(
            String::from_utf8(fs::read(&path).unwrap()).unwrap(),
            "B",
            "the context-only revert kept this content"
        );
    }
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn external_modification_conflict_rejects_file_revert_without_overwriting() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-conflict".to_string());
    let workspace_id = WorkspaceId("ws-conflict".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let clean_path = ws_root.join("clean.txt");
    let dirty_path = ws_root.join("dirty.txt");
    fs::write(&clean_path, b"clean-v1").unwrap();
    fs::write(&dirty_path, b"dirty-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Checkpoint 1 before edits
    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "clean.txt",
        "replace",
        Some(b"clean-v1"),
        Some(b"clean-v2"),
        1,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "dirty.txt",
        "replace",
        Some(b"dirty-v1"),
        Some(b"dirty-v2"),
        2,
        true,
    );
    handle.submit_turn(TurnRequest::new("Turn 2 wrote clean and dirty")).await.unwrap();

    // 外部编辑器手工改动 dirty.txt，制造 BLAKE3 不匹配！
    let external_content = b"USER HAND EDITED - MUST NOT OVERWRITE";
    fs::write(&dirty_path, external_content).unwrap();

    let rev = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1.clone()),
            mode: RevertMode::Both,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();

    let rej = rev.rejection.expect("must reject on external modification");
    assert_eq!(rej.code, RejectionCode::RestoreExternalModified);
    let rep = rev.file_report.expect("conflict report");
    assert!(!rep.all_restored);
    assert_eq!(rep.conflicts.len(), 1);
    assert_eq!(rep.conflicts[0].path_display, "dirty.txt");
    assert_eq!(rep.conflicts[0].code, RejectionCode::RestoreExternalModified);
    // SPEC 1.8：绝不覆盖用户外部修改（保留冲突文件），其余无冲突文件按计划恢复！
    assert_eq!(fs::read(&dirty_path).unwrap(), external_content);
    assert_eq!(fs::read(&clean_path).unwrap(), b"clean-v1");
    assert_eq!(rep.restored_paths, vec!["clean.txt".to_string()]);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn revert_preflight_fails_with_zero_disk_changes_on_expired_seq_or_bad_blob() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-preflight-zero".to_string());
    let workspace_id = WorkspaceId("ws-preflight-zero".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let a_path = ws_root.join("a.txt");
    let b_path = ws_root.join("b.txt");
    fs::write(&a_path, b"a-v1").unwrap();
    fs::write(&b_path, b"b-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "a.txt",
        "replace",
        Some(b"a-v1"),
        Some(b"a-v2"),
        1,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "b.txt",
        "replace",
        Some(b"b-v1"),
        Some(b"b-v2"),
        2,
        true,
    );
    handle.submit_turn(TurnRequest::new("Turn 2 wrote a & b")).await.unwrap();

    // 1A: 过期 expected_seq -> 返回 RevisionConflict 且磁盘零改动
    let err_seq = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1.clone()),
            mode: RevertMode::Both,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: Some(0),
            operation_id: None,
        })
        .await
        .unwrap_err();
    assert!(err_seq.to_string().contains("conflict") || err_seq.to_string().contains("revision"));
    assert_eq!(fs::read(&a_path).unwrap(), b"a-v2");
    assert_eq!(fs::read(&b_path).unwrap(), b"b-v2");

    // 1B: 篡改第二个文件的前置快照 Blob 内容使其 BLAKE3 不匹配 -> 第一个文件 a.txt 也必须零改动！
    let _ = ((), ());
    let b_blob: String = store
        .read_with(|conn| {
            let h: String =
                conn.query_row("SELECT before_blob_hash FROM file_change WHERE path_key = 'b.txt' LIMIT 1", (), |r| {
                    r.get(0)
                })?;
            Ok(h)
        })
        .unwrap();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE blob SET storage = 'inline', inline_data = ?1, relpath = NULL WHERE hash = ?2",
                (b"corrupted-bytes".as_slice(), b_blob.as_str()),
            )?;
            Ok(())
        })
        .unwrap();

    let err_blob = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1),
            mode: RevertMode::FilesOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap_err();
    assert!(err_blob.to_string().contains("corrupted"));
    assert_eq!(fs::read(&a_path).unwrap(), b"a-v2", "preflight failure must leave earlier files untouched");
    assert_eq!(fs::read(&b_path).unwrap(), b"b-v2");

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn revert_multi_file_partial_io_error_stops_remaining_and_commits_restored() {
    struct FailSecondHook {
        target_fail: std::path::PathBuf,
    }
    impl RestoreApplyHook for FailSecondHook {
        fn before_apply(&self, abs_path: &Path) -> Result<(), std::io::Error> {
            if abs_path == self.target_fail {
                Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected disk write failure"))
            } else {
                Ok(())
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-partial-io".to_string());
    let workspace_id = WorkspaceId("ws-partial-io".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(ws_root.join(name), format!("{name}-v1")).unwrap();
    }

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    for (idx, name) in ["a.txt", "b.txt", "c.txt"].iter().enumerate() {
        record_disk_and_store_write(
            &store,
            &workspace_id,
            &session_id,
            &ws_root,
            name,
            "replace",
            Some(format!("{name}-v1").as_bytes()),
            Some(format!("{name}-v2").as_bytes()),
            idx as u64 + 1,
            true,
        );
    }
    handle.submit_turn(TurnRequest::new("Turn 2 wrote a,b,c")).await.unwrap();
    handle.shutdown().await.unwrap();

    // Match the restore planner's resolved spelling, including on Windows.
    let hook = Arc::new(FailSecondHook {
        target_fail: harness_tools::files::resolve_workspace_path(&ws_root, "b.txt").unwrap().abs,
    });
    let outcome = execute_store_revert_with_hook(
        &store,
        &RevertRequest {
            session_id: session_id.clone(),
            target: RevertTarget::Checkpoint(cp1),
            mode: RevertMode::FilesOnly,
            workspace_root: Some(ws_root.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        },
        &test_context_config(200_000, ContextLimits::default()),
        &HarnessFeatures::default(),
        Some(hook),
    )
    .unwrap();

    let rep = outcome.file_report.unwrap();
    assert!(!rep.all_restored);
    assert_eq!(rep.restored_paths, vec!["a.txt".to_string()]);
    assert_eq!(rep.unrestored_paths, vec!["b.txt".to_string(), "c.txt".to_string()]);
    assert!(rep.partial_io_error.is_some());
    assert_eq!(outcome.rejection.as_ref().map(|r| r.code), Some(RejectionCode::OperationUncertain));
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"a.txt-v1");
    assert_eq!(fs::read(ws_root.join("b.txt")).unwrap(), b"b.txt-v2");
    assert_eq!(fs::read(ws_root.join("c.txt")).unwrap(), b"c.txt-v2");

    let phases = recorded_file_phases(&store, &session_id);
    assert_eq!((&*phases["a.txt"], &*phases["b.txt"], &*phases["c.txt"]), ("restored", "applied", "applied"));
}

#[test]
fn revert_conflicts_on_interleaved_parent_and_child_journals() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("chain-parent");
    let wid = WorkspaceId::new("chain-workspace");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let child = SessionId::new("chain-child");
    let other = SessionId::new("chain-other");
    for session in [&child, &other] {
        store
            .create_session(CreateSessionRequest {
                session_id: session.clone(),
                workspace_id: wid.clone(),
                title: "chain fixture".into(),
                baseline_tier: Tier::Med,
                backend_id: "test-provider".into(),
                model_id: "test-model".into(),
                features_json: json!({}),
                policy_json: json!({}),
                settings_json: json!({}),
                created_at_ms: 100,
                event_id: EventId::new(format!("created-{session}")),
                command: None,
            })
            .unwrap();
    }
    store
        .write_with(|tx, _| {
            tx.execute("UPDATE session SET parent_session_id='chain-parent' WHERE id='chain-child'", [])?;
            Ok(())
        })
        .unwrap();
    for (index, (name, first)) in [("parent.txt", &sid), ("child.txt", &child)].into_iter().enumerate() {
        let i = 3 * index as u64;
        record_disk_and_store_write(
            &store,
            &wid,
            first,
            &root,
            name,
            "replace",
            Some(b"base"),
            Some(b"ours-1"),
            i + 1,
            true,
        );
        record_disk_and_store_write(
            &store,
            &wid,
            &other,
            &root,
            name,
            "replace",
            Some(b"ours-1"),
            Some(b"other"),
            i + 2,
            true,
        );
        record_disk_and_store_write(
            &store,
            &wid,
            &sid,
            &root,
            name,
            "replace",
            Some(b"other"),
            Some(b"ours-2"),
            i + 3,
            true,
        );
    }
    record_disk_and_store_write(&store, &wid, &child, &root, "clean.txt", "create", None, Some(b"clean"), 7, true);
    let outcome = execute_store_revert_with_hook(
        &store,
        &RevertRequest {
            session_id: sid,
            target: RevertTarget::Seq(1),
            mode: RevertMode::FilesOnly,
            workspace_root: Some(root.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        },
        &test_context_config(200_000, ContextLimits::default()),
        &HarnessFeatures::default(),
        None,
    )
    .unwrap();
    let report = outcome.file_report.unwrap();
    assert_eq!(report.restored_paths, vec!["clean.txt"]);
    assert_eq!(
        report.conflicts.iter().map(|c| c.path_display.as_str()).collect::<Vec<_>>(),
        vec!["child.txt", "parent.txt"]
    );
    assert!(report
        .conflicts
        .iter()
        .all(|c| c.code == RejectionCode::RestoreExternalModified && c.reason.contains("discontinuous")));
    for name in ["child.txt", "parent.txt"] {
        assert_eq!(fs::read(root.join(name)).unwrap(), b"ours-2");
    }
}

#[test]
fn revert_delete_waits_for_the_shared_path_writer_and_rechecks() {
    use std::sync::mpsc;
    use std::time::Duration;

    struct Ready(mpsc::Sender<()>);
    impl RestoreApplyHook for Ready {
        fn before_apply(&self, _: &Path) -> std::io::Result<()> {
            self.0.send(()).unwrap();
            Ok(())
        }
    }
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("locked-delete");
    let wid = WorkspaceId::new("locked-delete-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    record_disk_and_store_write(&store, &wid, &sid, &root, "created.txt", "create", None, Some(b"original"), 1, true);
    let path = root.canonicalize().unwrap().join("created.txt");
    let lock = harness_tools::files::file_write_lock(&path).unwrap();
    let guard = lock.lock().unwrap();
    let (ready, at_apply) = mpsc::channel();
    let (done, complete) = mpsc::channel();
    let restore = std::thread::spawn(move || {
        let result = execute_store_revert_with_hook(
            &store,
            &RevertRequest {
                session_id: sid,
                target: RevertTarget::Seq(1),
                mode: RevertMode::FilesOnly,
                workspace_root: Some(root),
                context_revert_mode: ContextRevertMode::Truncate,
                expected_seq: None,
                operation_id: None,
            },
            &test_context_config(200_000, ContextLimits::default()),
            &HarnessFeatures::default(),
            Some(Arc::new(Ready(ready))),
        );
        let _ = done.send(());
        result
    });
    at_apply.recv_timeout(Duration::from_secs(10)).unwrap();
    let completed_while_locked = complete.recv_timeout(Duration::from_millis(150)).is_ok();
    let untouched = fs::read(&path).as_deref().ok() == Some(&b"original"[..]);
    fs::write(&path, b"concurrent writer").unwrap();
    drop(guard);
    let report = restore.join().unwrap().unwrap().file_report.unwrap();
    assert!(!completed_while_locked && untouched);
    assert_eq!(report.conflicts.len(), 1);
    assert_eq!(report.conflicts[0].code, RejectionCode::RestoreExternalModified);
    assert_eq!(fs::read(&path).unwrap(), b"concurrent writer");
}

#[tokio::test]
async fn revert_sync_barrier_cas_write_and_delete_recheck_catch_external_race() {
    struct RaceModifyHook {
        write_race: std::path::PathBuf,
        delete_race: std::path::PathBuf,
    }
    impl RestoreApplyHook for RaceModifyHook {
        fn before_apply(&self, abs_path: &Path) -> Result<(), std::io::Error> {
            if abs_path == self.write_race {
                fs::write(abs_path, b"RACE-WRITE-EDITED")?;
            } else if abs_path == self.delete_race {
                fs::write(abs_path, b"RACE-DELETE-EDITED")?;
            }
            Ok(())
        }
    }

    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-cas-race".to_string());
    let workspace_id = WorkspaceId("ws-cas-race".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    fs::write(ws_root.join("modify.txt"), b"modify-v1").unwrap();
    fs::write(ws_root.join("ok.txt"), b"ok-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "modify.txt",
        "replace",
        Some(b"modify-v1"),
        Some(b"modify-v2"),
        1,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "created.txt",
        "create",
        None,
        Some(b"created-v1"),
        2,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "ok.txt",
        "replace",
        Some(b"ok-v1"),
        Some(b"ok-v2"),
        3,
        true,
    );
    handle.submit_turn(TurnRequest::new("Turn 2 wrote 3 files")).await.unwrap();
    handle.shutdown().await.unwrap();

    let hook = Arc::new(RaceModifyHook {
        write_race: harness_tools::files::resolve_workspace_path(&ws_root, "modify.txt").unwrap().abs,
        delete_race: harness_tools::files::resolve_workspace_path(&ws_root, "created.txt").unwrap().abs,
    });
    let outcome = execute_store_revert_with_hook(
        &store,
        &RevertRequest {
            session_id: session_id.clone(),
            target: RevertTarget::Checkpoint(cp1),
            mode: RevertMode::FilesOnly,
            workspace_root: Some(ws_root.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        },
        &test_context_config(200_000, ContextLimits::default()),
        &HarnessFeatures::default(),
        Some(hook),
    )
    .unwrap();

    let rep = outcome.file_report.unwrap();
    assert!(!rep.all_restored);
    assert_eq!(rep.restored_paths, vec!["ok.txt".to_string()]);
    assert_eq!(rep.conflicts.len(), 2);
    assert!(rep.conflicts.iter().all(|c| c.code == RejectionCode::RestoreExternalModified));
    assert_eq!(fs::read(ws_root.join("modify.txt")).unwrap(), b"RACE-WRITE-EDITED");
    assert_eq!(fs::read(ws_root.join("created.txt")).unwrap(), b"RACE-DELETE-EDITED");
    assert_eq!(fs::read(ws_root.join("ok.txt")).unwrap(), b"ok-v1");
}

#[tokio::test]
async fn context_revert_after_handoff_and_squash_restores_target_dialogue() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-ctx-revert".to_string());
    let workspace_id = WorkspaceId("ws-ctx-revert".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Turn 1 -> cp1
    handle.submit_turn(TurnRequest::new("First turn dialogue marker")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // Post-cp1 note + Turn 2 + SkeletalHandoff
    handle
        .record_note(LedgerNoteEntry {
            id: "note-after-cp1".to_string(),
            kind: "progress".to_string(),
            task_key: Some("later-task".to_string()),
            status: Some("active".to_string()),
            content: "Should disappear on revert to cp1".to_string(),
            evidence_seq: None,
            is_pinned: false,
        })
        .await
        .unwrap();
    handle.submit_turn(TurnRequest::new("Second turn filler")).await.unwrap();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();

    // 回退至 handoff 之前的 cp1：必须精确恢复第一轮对话！
    let rev1 = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1.clone()),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    let active_json1 = serde_json::to_string(&rev1.active_messages).unwrap();
    assert!(active_json1.contains("First turn dialogue marker"));
    assert!(!active_json1.contains("Second turn filler"));
    assert!(
        !handle.context_snapshot().await.unwrap().tower_state.notes.iter().any(|n| n.id == "note-after-cp1"),
        "post-target note must be excluded"
    );

    // 再执行 Squash 折叠后回退到回退前/目标检查点 cp1：同样恢复第一轮对话，去掉 SystemSquash！
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "x.txt",
        "create",
        None,
        Some(b"v1"),
        1,
        true,
    );
    handle.submit_turn(TurnRequest::new("Third turn before squash")).await.unwrap();
    let cp_before_squash = cp1.clone();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp_before_squash.clone()),
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    let rev2 = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp_before_squash),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    let active_json2 = serde_json::to_string(&rev2.active_messages).unwrap();
    assert!(active_json2.contains("First turn dialogue marker"));
    assert!(!active_json2.contains("Third turn before squash"));
    assert!(!rev2.active_messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. }))));

    handle.shutdown().await.unwrap();

    let restarted = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(restarted.window_messages, rev2.active_messages);
}

#[tokio::test]
async fn revert_preserves_consistent_checkpoint_list_and_active_across_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-cp-parity".to_string());
    let workspace_id = WorkspaceId("ws-cp-parity".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Turn 1")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
    handle.submit_turn(TurnRequest::new("Turn 2")).await.unwrap();

    let rev = handle
        .revert(ActorRevertRequest {
            target: RevertTarget::Checkpoint(cp1),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();

    let online_snap = handle.context_snapshot().await.unwrap();
    assert_eq!(online_snap.active_checkpoint_id, rev.new_checkpoint.as_ref().map(|c| c.checkpoint_id.clone()));
    handle.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.checkpoints, online_snap.checkpoints);
    assert_eq!(reconstructed.active_checkpoint_id, online_snap.active_checkpoint_id);
}

#[tokio::test]
async fn revert_emits_file_change_restored_for_every_change_id() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let file_path = ws.join("target.txt");
    fs::write(&file_path, b"v0").unwrap();
    let sid = SessionId::new("sess-fc-all");
    let wid = WorkspaceId::new("ws-fc-all");
    let store = open_store_with_session(tmp.path(), &ws, &sid, &wid);

    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([FakeStepScript::text("ok")]);
    let cfg =
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), shared_opus_router("sess-fc-all", Tier::Med))
            .with_store(store.clone())
            .with_workspace(wid.clone(), ws.clone())
            .with_context_config(ContextAssemblyConfig::default());
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();
    actor.submit_turn(TurnRequest::new("seed checkpoint")).await.unwrap();
    let cp0 = actor.context_snapshot().await.unwrap().active_checkpoint_id.expect("seeded checkpoint");
    actor.shutdown().await.unwrap();

    for (idx, (before, after)) in
        [(b"v0".as_slice(), b"v1".as_slice()), (b"v1".as_slice(), b"v2".as_slice())].into_iter().enumerate()
    {
        let seq = idx + 1;
        let change_id = ChangeId::new(format!("chg-{seq}"));
        fs::write(&file_path, after).unwrap();
        store
            .record_file_change(RecordFileChangeRequest {
                change_id: change_id.clone(),
                workspace_id: wid.clone(),
                session_id: sid.clone(),
                call_id: None,
                source_checkpoint_id: None,
                path_display: "target.txt".into(),
                path_key: "target.txt".into(),
                operation: "replace".into(),
                before_bytes: Some(before.to_vec()),
                after_bytes: None,
                unified_diff: String::new(),
                phase: "prepared".into(),
                event_id: EventId::new(format!("ev-prep-{seq}")),
                at_ms: 1_700_000_000_200 + seq as i64,
            })
            .unwrap();
        store
            .complete_prepared_file_change(CompletePreparedFileChangeRequest {
                change_id,
                session_id: sid.clone(),
                after_bytes: Some(after.to_vec()),
                unified_diff: String::new(),
                event_id: EventId::new(format!("ev-done-{seq}")),
                at_ms: 1_700_000_000_300 + seq as i64,
            })
            .unwrap();
    }

    let outcome = harness_runtime::execute_store_revert(
        &store,
        &RevertRequest {
            session_id: sid,
            target: RevertTarget::Checkpoint(cp0),
            mode: RevertMode::FilesOnly,
            workspace_root: Some(ws.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        },
        &ContextAssemblyConfig::default(),
        &HarnessFeatures::default(),
    )
    .unwrap();

    assert_eq!(fs::read(&file_path).unwrap(), b"v0");
    let restored_ids: BTreeSet<String> = outcome
        .persisted_events
        .iter()
        .filter_map(|(_, ev)| match ev {
            PersistentEvent::FileChange { change_id, phase: FileChangePhase::Restored, .. } => {
                Some(change_id.0.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        restored_ids,
        BTreeSet::from(["chg-1".to_string(), "chg-2".to_string()]),
        "FileChange(Restored) must be emitted for EVERY restored change_id"
    );
}
