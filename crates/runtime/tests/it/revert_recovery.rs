//! A revert that fails half way or is cut off by a crash.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use harness_runtime::{
    execute_store_revert_with_hook, reconstruct_session_context_from_events, ContextRevertMode, RestoreApplyHook,
    RevertRequest, RevertTarget, SessionActorConfig, SessionActorHandle, TurnRequest,
};
use harness_store::{Store, StoreConfig, StoreError};
use harness_types::features::ContextLimits;
use harness_types::rpc::RevertMode;
use harness_types::{HarnessFeatures, RequestCapabilities, SessionId, WorkspaceId};
use serde_json::Value;
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::files::record_disk_and_store_write;
use crate::support::open_store_with_session;
use crate::support::scripted::{RecordingBackend, ScriptedToolRunner};

/// The phase of each path in its newest file.change event.
pub(crate) fn recorded_file_phases(store: &Store, session: &SessionId) -> BTreeMap<String, String> {
    store
        .read_with(|c| {
            let mut query = c.prepare(
                "SELECT json_extract(payload_json,'$.path_key'), json_extract(payload_json,'$.phase')
                 FROM event WHERE stream_id=?1 AND type='file.change' ORDER BY seq",
            )?;
            let rows = query.query_map([session.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

#[tokio::test]
async fn both_revert_tx_commit_failure_compensates_disk_back_to_pre_revert_state() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-revert-comp".to_string());
    let workspace_id = WorkspaceId("ws-revert-comp".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    // Turn 0 ends with cp0: a.txt and c.txt exist, b.txt does not.
    fs::write(ws_root.join("a.txt"), b"v1-original").unwrap();
    fs::write(ws_root.join("c.txt"), b"c-original").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp0 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // Turn 1 overwrites a.txt, creates b.txt and deletes c.txt.
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "a.txt",
        "replace",
        Some(b"v1-original"),
        Some(b"v2-agent-edit"),
        1,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "b.txt",
        "create",
        None,
        Some(b"agent-created-b"),
        2,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "c.txt",
        "delete",
        Some(b"c-original"),
        None,
        3,
        true,
    );
    handle.submit_turn(TurnRequest::new("Mutate files")).await.unwrap();
    let pre_revert_snap = handle.context_snapshot().await.unwrap();
    handle.shutdown().await.unwrap();

    // All files are restored, then the commit fails.
    struct FailOnCommitHook {
        applied: Mutex<Vec<String>>,
        saw_a_restored_before_commit: Mutex<bool>,
        fail_compensate_on: Option<String>,
    }
    impl RestoreApplyHook for FailOnCommitHook {
        fn before_apply(&self, abs_path: &Path) -> Result<(), std::io::Error> {
            self.applied.lock().unwrap().push(abs_path.file_name().unwrap().to_string_lossy().to_string());
            Ok(())
        }
        fn before_store_commit(&self) -> Result<(), StoreError> {
            // At this moment the disk is already restored.
            let a_path = self.applied.lock().unwrap().iter().find(|n| *n == "a.txt").cloned();
            if a_path.is_some() {
                *self.saw_a_restored_before_commit.lock().unwrap() = true;
            }
            Err(StoreError::InvalidArgument("forced final tx commit failure".to_string()))
        }
        fn before_compensate(&self, abs_path: &Path) -> Result<(), std::io::Error> {
            if let Some(ref target) = self.fail_compensate_on {
                if abs_path.to_string_lossy().contains(target) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated compensation i/o error",
                    ));
                }
            }
            Ok(())
        }
    }

    let hook = Arc::new(FailOnCommitHook {
        applied: Mutex::new(Vec::new()),
        saw_a_restored_before_commit: Mutex::new(false),
        fail_compensate_on: None,
    });
    let res = execute_store_revert_with_hook(
        &store,
        &RevertRequest {
            session_id: session_id.clone(),
            target: RevertTarget::Checkpoint(cp0.clone()),
            mode: RevertMode::Both,
            workspace_root: Some(ws_root.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        },
        &test_context_config(200_000, ContextLimits::default()),
        &HarnessFeatures::default(),
        Some(hook.clone()),
    );
    assert!(res.is_err(), "forced final tx failure must return Err");
    assert!(*hook.saw_a_restored_before_commit.lock().unwrap());

    // All three kinds of change are back on disk.
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"v2-agent-edit");
    assert_eq!(fs::read(ws_root.join("b.txt")).unwrap(), b"agent-created-b");
    assert!(!ws_root.join("c.txt").exists(), "c.txt must be deleted back after compensation");

    // The store knows nothing of a revert.
    let post_fail_ctx = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(post_fail_ctx.window_messages.len(), pre_revert_snap.window_messages.len());
    let phases = recorded_file_phases(&store, &session_id);
    assert!(!phases.is_empty() && phases.values().all(|phase| phase == "applied"), "{phases:?}");

    // If a file cannot be put back, the error names it and says why.
    let fail_comp_hook = Arc::new(FailOnCommitHook {
        applied: Mutex::new(Vec::new()),
        saw_a_restored_before_commit: Mutex::new(false),
        fail_compensate_on: Some("b.txt".to_string()),
    });
    let err = execute_store_revert_with_hook(
        &store,
        &RevertRequest {
            session_id: session_id.clone(),
            target: RevertTarget::Checkpoint(cp0),
            mode: RevertMode::Both,
            workspace_root: Some(ws_root.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        },
        &test_context_config(200_000, ContextLimits::default()),
        &HarnessFeatures::default(),
        Some(fail_comp_hook),
    )
    .unwrap_err();
    let err_msg = err.to_string();
    assert!(err_msg.contains("b.txt"), "error must include failed compensation path: {err_msg}");
    assert!(
        err_msg.contains("simulated compensation i/o error"),
        "error must include compensation failure reason: {err_msg}"
    );
}

#[tokio::test]
async fn revert_commit_failure_treats_created_then_deleted_file_as_compensated() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-revert-comp-noop".to_string());
    let workspace_id = WorkspaceId("ws-revert-comp-noop".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    fs::write(ws_root.join("a.txt"), b"v1-original").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();
    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp0 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // d.txt was created and deleted again, so it is not on disk before or after the revert.
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "a.txt",
        "replace",
        Some(b"v1-original"),
        Some(b"v2-agent-edit"),
        1,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "d.txt",
        "create",
        None,
        Some(b"agent-created-d"),
        2,
        true,
    );
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "d.txt",
        "delete",
        Some(b"agent-created-d"),
        None,
        3,
        true,
    );
    handle.submit_turn(TurnRequest::new("Mutate files")).await.unwrap();
    handle.shutdown().await.unwrap();

    struct FailOnCommit;
    impl RestoreApplyHook for FailOnCommit {
        fn before_apply(&self, _abs_path: &Path) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn before_store_commit(&self) -> Result<(), StoreError> {
            Err(StoreError::InvalidArgument("forced final tx commit failure".to_string()))
        }
    }
    let req = RevertRequest {
        session_id: session_id.clone(),
        target: RevertTarget::Checkpoint(cp0),
        mode: RevertMode::Both,
        workspace_root: Some(ws_root.clone()),
        context_revert_mode: ContextRevertMode::Truncate,
        expected_seq: None,
        operation_id: None,
    };
    let cfg = test_context_config(200_000, ContextLimits::default());
    let err =
        execute_store_revert_with_hook(&store, &req, &cfg, &HarnessFeatures::default(), Some(Arc::new(FailOnCommit)))
            .unwrap_err()
            .to_string();
    assert!(err.contains("forced final tx commit failure"), "{err}");
    assert!(!err.contains("disk compensation failed"), "{err}");
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"v2-agent-edit");
    assert!(!ws_root.join("d.txt").exists());

    // Nothing is left to recover, so the next revert is not refused.
    execute_store_revert_with_hook(&store, &req, &cfg, &HarnessFeatures::default(), None)
        .expect("follow-up revert must not be blocked by a stale rewind intent");
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"v1-original");
    assert!(!ws_root.join("d.txt").exists());
}

#[test]
fn a_damaged_revert_record_stops_neither_the_start_nor_the_other_records() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let sid = SessionId::new("damaged-rewind");
    let store = open_store_with_session(tmp.path(), &root, &sid, &WorkspaceId::new("work"));
    let good = serde_json::json!({"session_id": sid, "workspace_root": root, "files": [], "conflicts": []}).to_string();
    let left: Vec<(String, String)> = store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO stream(id,kind) VALUES ('@rewind-recovery:work','session')", [])?;
            // Recovery takes the newest record first, so the damaged ones come before the good one.
            for (seq, id, data) in [(1, "good", Some(good.as_str())), (2, "no-data", None), (3, "garbage", Some("{}"))]
            {
                tx.execute(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                     VALUES (?1,'@rewind-recovery:work',?2,'rewind.intent.pending',1,0,'{}')",
                    (id, seq),
                )?;
                if let Some(data) = data {
                    tx.execute("INSERT INTO meta(key,value_json) VALUES ('rewind_intent:'||?1,?2)", (id, data))?;
                }
            }
            Ok(())
        })
        .and_then(|()| harness_runtime::rewind::recover_interrupted_reverts(&store))
        .and_then(|()| {
            store.read_with(|c| {
                let mut rows =
                    c.prepare("SELECT event_id,type FROM event WHERE stream_id='@rewind-recovery:work' ORDER BY seq")?;
                let left = rows.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
                Ok(left)
            })
        })
        .unwrap();
    let set_aside = |id: &str| (id.to_owned(), "rewind.intent.conflict".to_owned());
    assert_eq!(left, [set_aside("no-data"), set_aside("garbage")]);
}

#[test]
fn rewind_crash_recovery_respects_the_commit_boundary() {
    use harness_runtime::rewind::recover_interrupted_reverts;

    struct CrashAtCommit {
        committed: bool,
    }
    impl RestoreApplyHook for CrashAtCommit {
        fn before_apply(&self, _: &Path) -> Result<(), std::io::Error> {
            Ok(())
        }
        fn before_store_commit(&self) -> Result<(), StoreError> {
            if self.committed {
                Ok(())
            } else {
                Err(StoreError::ChannelClosed)
            }
        }
        fn before_compensate(&self, _: &Path) -> Result<(), std::io::Error> {
            // Simulate losing the process (and its in-memory compensation bytes).
            Err(std::io::Error::other("process disappeared before compensation"))
        }
        fn after_store_commit(&self) {
            assert!(!self.committed, "process disappeared before intent cleanup");
        }
    }

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for (committed, external_edit) in [(false, false), (false, true), (true, false)] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir(&root).unwrap();
        let sid = SessionId::new("crashed-rewind");
        let wid = WorkspaceId::new("work");
        let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
        let cfg = test_context_config(200_000, ContextLimits::default());
        let features = HarnessFeatures::default();
        runtime.block_on(async {
            let handle = SessionActorHandle::spawn(
                SessionActorConfig::new(sid.clone(), features.clone(), one_provider_router(&sid))
                    .with_store(store.clone())
                    .with_workspace(wid.clone(), root.clone())
                    .with_context_config(cfg.clone()),
                Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![])),
                Arc::new(ScriptedToolRunner::new(vec![])),
            )
            .unwrap();
            handle.submit_turn(TurnRequest::new("before")).await.unwrap();
            let target = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();
            // a: restore a changed file; b: delete an agent-created file; c: recreate an agent-deleted file.
            let large_after = vec![b'z'; 40 * 1024];
            record_disk_and_store_write(
                &store,
                &wid,
                &sid,
                &root,
                "a.txt",
                "replace",
                Some(b"old"),
                Some(&large_after),
                1,
                true,
            );
            record_disk_and_store_write(&store, &wid, &sid, &root, "b.txt", "create", None, Some(b"new"), 2, true);
            record_disk_and_store_write(&store, &wid, &sid, &root, "c.txt", "delete", Some(b"deleted"), None, 3, true);
            handle.submit_turn(TurnRequest::new("after")).await.unwrap();
            handle.shutdown().await.unwrap();
            let before = reconstruct_session_context_from_events(&store, &sid).unwrap();
            // Force recovery to rely on a snapshot saved from the sampled disk bytes, not an existing after_blob_hash.
            let hash = blake3::hash(&large_after).to_hex().to_string();
            store
                .write_with(move |tx, _| {
                    tx.execute(
                        "UPDATE blob SET storage='evicted',inline_data=NULL,relpath=NULL WHERE hash=?1",
                        [&hash],
                    )?;
                    Ok(())
                })
                .unwrap();
            let req = RevertRequest {
                session_id: sid.clone(),
                target: RevertTarget::Checkpoint(target),
                mode: RevertMode::Both,
                workspace_root: Some(root.clone()),
                context_revert_mode: ContextRevertMode::Truncate,
                expected_seq: Some(before.last_seq),
                operation_id: None,
            };
            let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute_store_revert_with_hook(
                    &store,
                    &req,
                    &cfg,
                    &features,
                    Some(Arc::new(CrashAtCommit { committed })),
                )
            }));
            if committed {
                assert!(crash.is_err());
            } else {
                assert!(crash.unwrap().unwrap_err().to_string().contains("process disappeared before compensation"));
            }
            assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"old");
            assert!(!root.join("b.txt").exists());
            assert_eq!(fs::read(root.join("c.txt")).unwrap(), b"deleted");
            if external_edit {
                fs::write(root.join("a.txt"), b"user edit").unwrap();
            }

            let db_state = |store: &Store| {
                store
                    .read_with(|c| {
                        let phases: String =
                            c.query_row("SELECT group_concat(phase) FROM file_change", [], |r| r.get(0))?;
                        let records: (u64, u64, Option<String>) = c.query_row(
                            "SELECT sum(type='rewind.intent.pending'), sum(type='rewind.intent.completed'),
                     max(CASE WHEN type='provider.warning' THEN payload_json END) FROM event",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?;
                        Ok((phases, records))
                    })
                    .unwrap()
            };
            let expected_phases = if committed { "restored,restored,restored" } else { "applied,applied,applied" };
            assert_eq!(db_state(&store), (expected_phases.into(), (u64::from(!committed), u64::from(committed), None)));
            let root_dir = store.root_dir().to_owned();
            // Return only plain fixture data so the old Store can close before it is reopened.
            drop(store);
            let mut config = StoreConfig::new(root_dir);
            config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
            let restarted = Store::open(config).unwrap();
            let mut first_state = None;
            for _ in 0..2 {
                recover_interrupted_reverts(&restarted).unwrap();
                let (phases, (pending, completed, notice)) = db_state(&restarted);
                assert_eq!(phases, expected_phases);
                assert_eq!((pending, completed), (0, 0));
                if external_edit {
                    // The user learns which file kept its state, and only that one.
                    let notice: Value = serde_json::from_str(notice.as_deref().unwrap()).unwrap();
                    assert_eq!(notice["code"], "REVERT_INCOMPLETE");
                    let message = notice["message"].as_str().unwrap();
                    assert!(message.contains("a.txt") && !message.contains("b.txt"), "{message}");
                    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"user edit");
                } else {
                    assert!(notice.is_none());
                    assert_eq!(
                        fs::read(root.join("a.txt")).unwrap(),
                        if committed { b"old".as_slice() } else { &large_after }
                    );
                }
                if committed {
                    assert!(!root.join("b.txt").exists());
                    assert_eq!(fs::read(root.join("c.txt")).unwrap(), b"deleted");
                } else {
                    assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"new");
                    assert!(!root.join("c.txt").exists());
                }
                let context = reconstruct_session_context_from_events(&restarted, &sid).unwrap();
                if committed {
                    assert!(context.window_messages.len() < before.window_messages.len());
                    assert_eq!(context.tower_state.epoch_no, before.tower_state.epoch_no + 1);
                } else {
                    assert_eq!(context.last_seq, before.last_seq + u64::from(external_edit), "only the notice is new");
                    assert_eq!(context.window_messages, before.window_messages);
                    assert_eq!(context.tower_state.epoch_no, before.tower_state.epoch_no);
                }
                let state = (context.last_seq, notice);
                if let Some(first) = &first_state {
                    assert_eq!(first, &state);
                }
                first_state = Some(state);
            }
        });
    }
}
