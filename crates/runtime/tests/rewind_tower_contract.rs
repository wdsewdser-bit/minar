use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_core::Stream;
use harness_context::{
    estimate_tokens, HandoffAction, HandoffReason, HotFileEntry, LedgerNoteEntry, SquashOutcome,
};
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    execute_store_pin_toggle, execute_store_revert_with_hook, execute_store_rewind_squash,
    execute_store_skeletal_handoff, reconstruct_session_context_from_events, ActorCompactRequest,
    ActorRevertRequest, ContextAssemblyConfig, ContextRevertMode, ManualClock, RestoreApplyHook,
    RevertRequest, RevertTarget, RuntimeBackend, SessionActorConfig, SessionActorHandle,
    StoreRewindSquashRequest, TierRouterConfig, ToolExecResult, ToolRunner, TowerEngine,
    TurnRequest,
};
use harness_store::{
    CompletePreparedFileChangeRequest, CreateSessionRequest, RecordFileChangeRequest, Store,
    StoreConfig,
};
use harness_types::events::{Block, PinTargetKind, PreflightCompileStatus, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{
    CallId, ChangeId, EventId, HarnessFeatures, ModelEvent, ModelPoolItem,
    PreparedRequest, ProviderError, ProviderId, RejectionCode, RequestCapabilities, SessionId,
    ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget, TokenUsage, WorkspaceId,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn single_chunk_stream(events: Vec<ModelEvent>) -> ModelStream {
    struct VecStream {
        items: VecDeque<ModelEvent>,
    }
    impl Stream for VecStream {
        type Item = Result<ModelEvent, ProviderError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.items.pop_front().map(Ok))
        }
    }
    Box::pin(VecStream {
        items: events.into(),
    })
}

fn test_router_config(session_id: &SessionId) -> TierRouterConfig {
    let prov = ProviderId("test-provider".to_string());
    TierRouterConfig {
        session_id: session_id.clone(),
        baseline_tier: Tier::Med,
        tier_bindings: vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: prov.clone(),
                    model_id: "claude-haiku-4".to_string(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: prov.clone(),
                    model_id: "claude-sonnet-4".to_string(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::High,
                primary: TierBindingTarget {
                    provider_id: prov.clone(),
                    model_id: "claude-opus-4".to_string(),
                    default_thinking: ThinkingLevel::High,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::XHigh,
                primary: TierBindingTarget {
                    provider_id: prov.clone(),
                    model_id: "claude-opus-4-xhigh".to_string(),
                    default_thinking: ThinkingLevel::XHigh,
                },
                fallback: None,
            },
        ],
        enabled_pool: vec![
            ModelPoolItem {
                provider_id: prov.clone(),
                model_id: "claude-haiku-4".to_string(),
                alias: "low".to_string(),
                default_thinking: ThinkingLevel::Off,
                supports_vision: false,
                context_window: 200_000,
                max_output_tokens: 8_192,
            },
            ModelPoolItem {
                provider_id: prov.clone(),
                model_id: "claude-sonnet-4".to_string(),
                alias: "work".to_string(),
                default_thinking: ThinkingLevel::Medium,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: prov.clone(),
                model_id: "claude-opus-4".to_string(),
                alias: "high".to_string(),
                default_thinking: ThinkingLevel::High,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: prov,
                model_id: "claude-opus-4-xhigh".to_string(),
                alias: "xhigh".to_string(),
                default_thinking: ThinkingLevel::XHigh,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 32_768,
            },
        ],
    }
}

fn test_context_config(model_window: u64, limits: ContextLimits) -> ContextAssemblyConfig {
    let mut tier_models = BTreeMap::new();
    tier_models.insert(Tier::Med, vec!["work".to_string()]);
    tier_models.insert(Tier::High, vec!["high".to_string()]);
    ContextAssemblyConfig::new("LAYER1: Follow strict workspace safety & minimal diffs.")
        .with_model_window(model_window)
        .with_max_output_reserve(2_000)
        .with_limits(limits)
        .with_project_instructions("AGENTS.md: Rust monorepo using harness-store & harness-runtime.")
        .with_directory_tree("crates/\n  context/\n  runtime/\n  store/")
        .with_mcp_skills_index(vec!["fs.read".to_string(), "fs.edit".to_string()])
        .with_available_tier_models(tier_models)
        .with_auto_handoff_on_force(false)
}

#[derive(Clone)]
struct ScriptedStep {
    events: Vec<ModelEvent>,
}

struct RecordingBackend {
    caps: RequestCapabilities,
    steps: Mutex<VecDeque<ScriptedStep>>,
    recorded_requests: Mutex<Vec<PreparedRequest>>,
}

impl RecordingBackend {
    fn new(caps: RequestCapabilities, steps: Vec<ScriptedStep>) -> Self {
        Self {
            caps,
            steps: Mutex::new(steps.into()),
            recorded_requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<PreparedRequest> {
        self.recorded_requests.lock().unwrap().clone()
    }
}

impl RuntimeBackend for RecordingBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.caps.clone()
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        _cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.recorded_requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(ScriptedStep {
            events: vec![
                ModelEvent::TextDelta {
                    text: "default-ok".to_string(),
                },
                ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
            ],
        });
        Box::pin(async move { Ok(single_chunk_stream(step.events)) })
    }
}

struct ScriptedToolRunner {
    results: Mutex<VecDeque<ToolExecResult>>,
}

impl ScriptedToolRunner {
    fn new(results: Vec<ToolExecResult>) -> Self {
        Self {
            results: Mutex::new(results.into()),
        }
    }
}

impl ToolRunner for ScriptedToolRunner {
    fn execute(
        &self,
        _call_id: CallId,
        _name: String,
        _input: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let res = self
            .results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ToolExecResult::ok_readonly("ok"));
        Box::pin(async move { res })
    }
}

fn init_store_and_session(
    root: &Path,
    workspace_path: &Path,
    session_id: &SessionId,
    workspace_id: &WorkspaceId,
) -> Arc<Store> {
    let store = Arc::new(Store::open(StoreConfig::new(root.join("store"))).expect("open store"));
    let ws_id = workspace_id.clone();
    let ws_canon = workspace_path.to_string_lossy().to_string();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO workspace (id, path_display, path_key, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                (ws_id.as_str(), ws_canon.as_str(), ws_canon.as_str(), 1_700_000_000_000i64),
            )?;
            Ok(())
        })
        .expect("insert workspace");

    store
        .create_session(CreateSessionRequest {
            session_id: session_id.clone(),
            workspace_id: workspace_id.clone(),
            title: "w17 test session".to_string(),
            baseline_tier: Tier::Med,
            backend_id: "test-provider".to_string(),
            model_id: "claude-sonnet-4".to_string(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_700_000_000_100,
            event_id: EventId("ev-session-created".to_string()),
            command: None,
        })
        .expect("create session");
    store
}

fn record_disk_and_store_write(
    store: &Store,
    workspace_id: &WorkspaceId,
    session_id: &SessionId,
    workspace_root: &Path,
    rel_path: &str,
    operation: &str,
    before_bytes: Option<&[u8]>,
    after_bytes: Option<&[u8]>,
    change_seq: u64,
    write_disk: bool,
) {
    let target = workspace_root.join(rel_path);
    if write_disk {
        match after_bytes {
            Some(bytes) => {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).unwrap();
                }
                fs::write(&target, bytes).unwrap();
            }
            None => {
                if target.exists() {
                    fs::remove_file(&target).unwrap();
                }
            }
        }
    }

    let change_id = ChangeId(format!("chg-{change_seq}"));
    store
        .record_file_change(RecordFileChangeRequest {
            change_id: change_id.clone(),
            workspace_id: workspace_id.clone(),
            session_id: session_id.clone(),
            call_id: None,
            source_checkpoint_id: None,
            path_display: rel_path.to_string(),
            path_key: rel_path.to_string(),
            operation: operation.to_string(),
            before_bytes: before_bytes.map(|b| b.to_vec()),
            after_bytes: None,
            unified_diff: String::new(),
            phase: "prepared".to_string(),
            event_id: EventId(format!("ev-chg-prep-{change_seq}")),
            at_ms: 1_700_000_000_200 + change_seq as i64,
        })
        .expect("record prepared file_change");

    store
        .complete_prepared_file_change(CompletePreparedFileChangeRequest {
            change_id,
            session_id: session_id.clone(),
            after_bytes: after_bytes.map(|b| b.to_vec()),
            unified_diff: String::new(),
            event_id: EventId(format!("ev-chg-done-{change_seq}")),
            at_ms: 1_700_000_000_300 + change_seq as i64,
        })
        .expect("complete applied file_change");
}

#[tokio::test]
async fn three_way_revert_context_only_files_only_and_both_preserve_invariants() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-three-way".to_string());
    let workspace_id = WorkspaceId("ws-three-way".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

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
                    ModelEvent::TextDelta {
                        text: "Turn 1 baseline understood.".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 2 applied workspace modifications.".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 3 after ContextOnly revert.".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let features = HarnessFeatures::default();

    let cfg = SessionActorConfig::new(session_id.clone(), features.clone(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));

    let handle = SessionActorHandle::spawn(cfg, Arc::clone(&backend), tools).unwrap();

    // Turn 1 -> 产生 checkpoint 1
    let t1 = handle
        .submit_turn(TurnRequest::new("Establish checkpoint 1"))
        .await
        .unwrap();
    assert_eq!(t1.status, RunStatus::Succeeded);
    let cp1 = handle
        .context_snapshot()
        .await
        .unwrap()
        .active_checkpoint_id
        .expect("cp1 should exist");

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

    let t2 = handle
        .submit_turn(TurnRequest::new("Turn 2 modifies files"))
        .await
        .unwrap();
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
    let t3 = handle
        .submit_turn(TurnRequest::new("Continue cleanly from cp1"))
        .await
        .unwrap();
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
    let msg_count_before_files_revert = handle
        .context_snapshot()
        .await
        .unwrap()
        .window_messages
        .len();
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
        handle
            .context_snapshot()
            .await
            .unwrap()
            .window_messages
            .len(),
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
    let _t4 = handle
        .submit_turn(TurnRequest::new("Turn 4 before Both revert"))
        .await
        .unwrap();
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
        !snap_after_both
            .window_messages
            .iter()
            .any(|m| m.blocks.iter().any(|b| match b {
                Block::Text { text } => text.contains("Turn 4 before Both revert"),
                _ => false,
            })),
        "Both revert must truncate Turn 4 context too"
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn external_modification_conflict_rejects_file_revert_without_overwriting() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-conflict".to_string());
    let workspace_id = WorkspaceId("ws-conflict".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let clean_path = ws_root.join("clean.txt");
    let dirty_path = ws_root.join("dirty.txt");
    fs::write(&clean_path, b"clean-v1").unwrap();
    fs::write(&dirty_path, b"dirty-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Checkpoint 1 before edits
    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp1 = handle
        .context_snapshot()
        .await
        .unwrap()
        .active_checkpoint_id
        .unwrap();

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
async fn event_sourced_reconstruction_recovers_window_pins_notes_and_chapters_across_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-replay".to_string());
    let workspace_id = WorkspaceId("ws-replay".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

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
    let cfg1 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(ctx_cfg.clone());
    let h1 = SessionActorHandle::spawn(
        cfg1,
        backend1,
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();

    h1.submit_turn(TurnRequest::new("Turn 1 records inline note"))
        .await
        .unwrap();
    let snap1 = h1.context_snapshot().await.unwrap();
    assert!(!snap1.tower_state.notes.is_empty(), "inline <note> should be captured into tower");
    let first_user_msg_id = snap1.window_messages[0].id.0.clone();

    // 永久 Pin 第一条消息
    let pin_out = h1
        .toggle_pin(PinTargetKind::Message, &first_user_msg_id, true)
        .await
        .unwrap();
    assert!(pin_out.pinned && pin_out.changed);

    h1.submit_turn(TurnRequest::new(format!(
        "Turn 2 bulk history: {}",
        "architecture constraint detail ".repeat(1_200)
    )))
    .await
    .unwrap();
    h1.submit_turn(TurnRequest::new(format!(
        "Turn 3 bulk history: {}",
        "implementation plan analysis ".repeat(1_200)
    )))
    .await
    .unwrap();

    // 显式抽骨换窗生成 ChapterCard 并推进纪元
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

    // 模拟进程重启：仅从 Store 事件流重放，注入新 SessionActorHandle
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tower_state.epoch_no, 2);
    assert_eq!(reconstructed.tower_state.chapter_cards.len(), 1);
    assert!(
        reconstructed
            .tower_state
            .pinned_items
            .iter()
            .any(|p| p.kind == "message" && p.id == first_user_msg_id),
        "pinned message must reconstruct across restart"
    );
    assert!(
        reconstructed
            .tower_state
            .notes
            .iter()
            .any(|n| n.content.contains("Lock Layer 3 prefix per epoch")),
        "inline note must reconstruct across restart"
    );

    let backend2 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(ctx_cfg)
        .with_reconstructed_context(reconstructed);
    let h2 = SessionActorHandle::spawn(
        cfg2,
        backend2,
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let snap_after_restart = h2.context_snapshot().await.unwrap();
    assert_eq!(snap_after_restart.epoch_no, snap_before_drop.epoch_no);
    assert_eq!(
        snap_after_restart.tower_state.chapter_cards,
        snap_before_drop.tower_state.chapter_cards
    );
    assert_eq!(
        snap_after_restart.tower_state.sealed_layer3_text,
        snap_before_drop.tower_state.sealed_layer3_text
    );
    h2.shutdown().await.unwrap();
}

#[tokio::test]
async fn skeletal_tower_15k_budget_byte_stability_and_permanent_pins() {
    let session_id = SessionId("sess-tower-pins".to_string());
    let limits = ContextLimits::default();
    let ctx_cfg = test_context_config(200_000, limits);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 1 answer\n<note kind=\"constraint\" task=\"pin-note\" status=\"active\">Never regress prefix bytes</note>".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string() , native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 2 answer".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string() , native_finish_reason: None },
                ],
            },
        ],
    ));

    let handle = SessionActorHandle::spawn(
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
            .with_context_config(ctx_cfg),
        Arc::clone(&backend),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();

    // 写入高活跃度热文件与永久 Pin（FileSlice + Note）
    handle
        .upsert_hot_file(HotFileEntry {
            path_display: "crates/runtime/src/actor.rs".to_string(),
            rev_short: "abcd1234".to_string(),
            last_touched_seq: 1,
            is_pinned: false,
        })
        .await
        .unwrap();
    handle
        .toggle_pin(PinTargetKind::FileSlice, "crates/runtime/src/rewind.rs:1-40", true)
        .await
        .unwrap();
    handle
        .record_note(LedgerNoteEntry {
            id: "note-perm-1".to_string(),
            kind: "constraint".to_string(),
            task_key: Some("safety".to_string()),
            status: Some("active".to_string()),
            content: "Always check external BLAKE3 before restore".to_string(),
            evidence_seq: None,
            is_pinned: false,
        })
        .await
        .unwrap();
    handle
        .toggle_pin(PinTargetKind::Note, "note-perm-1", true)
        .await
        .unwrap();

    // Turn 1
    let t1 = handle
        .submit_turn(TurnRequest::new("First question with locked epoch prefix"))
        .await
        .unwrap();
    let msg1_id = handle.context_snapshot().await.unwrap().window_messages[0]
        .id
        .0
        .clone();
    handle
        .toggle_pin(PinTargetKind::Message, &msg1_id, true)
        .await
        .unwrap();

    // 同输入多次 assemble_current_context：100% 字节确定性
    let a1 = handle
        .assemble_current_context(vec![], vec![])
        .await
        .unwrap();
    let a2 = handle
        .assemble_current_context(vec![], vec![])
        .await
        .unwrap();
    assert_eq!(a1.canonical_bytes, a2.canonical_bytes);
    assert_eq!(a1.prefix_blob.blake3, a2.prefix_blob.blake3);
    assert!(a1.budget.layer3_within_cap);
    assert!(a1.budget.layer3_cap_tokens <= 15_000);
    assert!(
        estimate_tokens(a1.system_layers.get(2).map(String::as_str).unwrap_or("")) <= 15_000,
        "Layer 3 skeletal tower must respect 15k ceiling"
    );

    // Turn 2（同纪元）：前缀缓存 BLAKE3 必须与 Turn 1 完全一致！
    let t2 = handle
        .submit_turn(TurnRequest::new("Second question in same epoch"))
        .await
        .unwrap();
    assert_eq!(t1.epoch_no, t2.epoch_no);
    assert_eq!(
        t1.prefix_blake3, t2.prefix_blake3,
        "within an epoch, prefix_blake3 must remain byte-identical"
    );

    // 再追加超过 Tier 3（10k tokens）窗口的增量消息，驱动抽骨换窗生成 ChapterCard 并保持 Layer 3 <= 15k
    handle
        .submit_turn(TurnRequest::new(format!(
            "Turn 3 bulky context A: {}",
            "module dependency ledger summary ".repeat(1_200)
        )))
        .await
        .unwrap();
    handle
        .submit_turn(TurnRequest::new(format!(
            "Turn 4 bulky context B: {}",
            "workspace diff verification log ".repeat(1_200)
        )))
        .await
        .unwrap();

    // 执行 SkeletalHandoff（进入 epoch 2），验证全部 Pin（Message / FileSlice / Note）永驻 Tier 1
    let handoff = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert_eq!(handoff.epoch_no, 2);
    let post_handoff_assembled = handle
        .assemble_current_context(vec![], vec![])
        .await
        .unwrap();
    let layer3 = post_handoff_assembled
        .system_layers
        .get(2)
        .expect("layer3 must exist");
    assert!(layer3.contains("First question with locked epoch prefix"));
    assert!(layer3.contains("crates/runtime/src/rewind.rs:1-40"));
    assert!(layer3.contains("Always check external BLAKE3 before restore"));
    assert_eq!(
        handoff
            .handoff_result
            .as_ref()
            .unwrap()
            .new_chapter_card
            .as_ref()
            .map(|c| c.start_seq)
            .unwrap_or(0)
            >= 1,
        true
    );

    handle.shutdown().await.unwrap();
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
                            quota_bucket_id: None,
                        },
                    },
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string() , native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Found SessionActor definitions (readonly).".to_string(),
                    },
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
                            quota_bucket_id: None,
                        },
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string() , native_finish_reason: None },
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
                    ModelEvent::Finished { finish_reason: "tool_calls".to_string() , native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Applied patch, compile failed preflight.".to_string(),
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string() , native_finish_reason: None },
                ],
            },
        ],
    ));

    let tools = Arc::new(ScriptedToolRunner::new(vec![
        ToolExecResult::ok_readonly("match at actor.rs:1"),
        ToolExecResult {
            output: "patched src/lib.rs with syntax error".to_string(),
            is_error: false,
            applied_file_changes: 1,
            squash_requested: true,
            tracked_op_succeeded: true,
            preflight_status: Some(PreflightCompileStatus::Failed),
            slump_signal: None,
        },
    ]));

    let handle = SessionActorHandle::spawn(
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
            .with_context_config(ctx_cfg),
        backend,
        tools,
    )
    .unwrap();

    // 1. 只读探查回合（无写入且无 squash_transaction=true）：严禁自动 Squash，保留热缓存与前缀！
    let ro_out = handle
        .submit_turn(TurnRequest::new("Explore SessionActor safely"))
        .await
        .unwrap();
    assert_eq!(ro_out.status, RunStatus::Succeeded);
    assert!(!ro_out.squash_triggered);
    assert!(ro_out.hot_cache_preserved);
    assert!(
        ro_out
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::ReadonlyTxNoAutoSquash),
        "readonly exploration turn should surface READONLY_TX_NO_AUTO_SQUASH"
    );
    // 用量达到 52.5% -> 应产出 Hint 提示，不强制换窗
    assert_eq!(
        ro_out.handoff_decision.as_ref().map(|d| d.action),
        Some(HandoffAction::Hint)
    );

    // 2. 有写入但批次预检失败：同样拒绝 Squash 并保留热缓存（PREFLIGHT_FAILED_NO_SQUASH）
    let pf_out = handle
        .submit_turn(TurnRequest::new("Edit code with compile error"))
        .await
        .unwrap();
    assert!(!pf_out.squash_triggered);
    assert!(pf_out.hot_cache_preserved);
    assert!(
        pf_out
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::PreflightFailedNoSquash),
        "preflight failure must emit PREFLIGHT_FAILED_NO_SQUASH"
    );
    assert_eq!(
        ro_out.prefix_blake3, pf_out.prefix_blake3,
        "prefix_blake3 stays stable when squash is blocked"
    );

    handle.shutdown().await.unwrap();
}

// =========================================================================
// W17 审查修复回归测试（对应第 1~12 项）
// =========================================================================

#[tokio::test]
async fn revert_preflight_fails_with_zero_disk_changes_on_expired_seq_or_bad_blob() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-preflight-zero".to_string());
    let workspace_id = WorkspaceId("ws-preflight-zero".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let a_path = ws_root.join("a.txt");
    let b_path = ws_root.join("b.txt");
    fs::write(&a_path, b"a-v1").unwrap();
    fs::write(&b_path, b"b-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    let rec_a = record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "a.txt", "replace", Some(b"a-v1"), Some(b"a-v2"), 1, true,
    );
    let rec_b = record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "b.txt", "replace", Some(b"b-v1"), Some(b"b-v2"), 2, true,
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
    let _ = (rec_a, rec_b);
    let b_blob: String = store
        .read_with(|conn| {
            let h: String = conn.query_row(
                "SELECT before_blob_hash FROM file_change WHERE path_key = 'b.txt' LIMIT 1",
                (),
                |r| r.get(0),
            )?;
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
        fn before_apply(&self, abs_path: &std::path::Path) -> Result<(), std::io::Error> {
            if abs_path == self.target_fail {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "injected disk write failure",
                ))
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(ws_root.join(name), format!("{name}-v1")).unwrap();
    }

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

    let hook = Arc::new(FailSecondHook {
        target_fail: ws_root.join("b.txt"),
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
    assert_eq!(
        rep.unrestored_paths,
        vec!["b.txt".to_string(), "c.txt".to_string()]
    );
    assert!(rep.partial_io_error.is_some());
    assert_eq!(
        outcome.rejection.as_ref().map(|r| r.code),
        Some(RejectionCode::OperationUncertain)
    );
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"a.txt-v1");
    assert_eq!(fs::read(ws_root.join("b.txt")).unwrap(), b"b.txt-v2");
    assert_eq!(fs::read(ws_root.join("c.txt")).unwrap(), b"c.txt-v2");

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    let phase_of = |key: &str| {
        reconstructed
            .file_changes
            .iter()
            .find(|c| c.path_key == key)
            .unwrap()
            .phase
    };
    assert_eq!(phase_of("a.txt"), harness_types::events::FileChangePhase::Restored);
    assert_eq!(phase_of("b.txt"), harness_types::events::FileChangePhase::Applied);
    assert_eq!(phase_of("c.txt"), harness_types::events::FileChangePhase::Applied);
}

#[tokio::test]
async fn revert_sync_barrier_cas_write_and_delete_recheck_catch_external_race() {
    struct RaceModifyHook {
        write_race: std::path::PathBuf,
        delete_race: std::path::PathBuf,
    }
    impl RestoreApplyHook for RaceModifyHook {
        fn before_apply(&self, abs_path: &std::path::Path) -> Result<(), std::io::Error> {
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    fs::write(ws_root.join("modify.txt"), b"modify-v1").unwrap();
    fs::write(ws_root.join("ok.txt"), b"ok-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "modify.txt", "replace", Some(b"modify-v1"), Some(b"modify-v2"), 1, true,
    );
    record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "created.txt", "create", None, Some(b"created-v1"), 2, true,
    );
    record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "ok.txt", "replace", Some(b"ok-v1"), Some(b"ok-v2"), 3, true,
    );
    handle.submit_turn(TurnRequest::new("Turn 2 wrote 3 files")).await.unwrap();
    handle.shutdown().await.unwrap();

    let hook = Arc::new(RaceModifyHook {
        write_race: ws_root.join("modify.txt"),
        delete_race: ws_root.join("created.txt"),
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
    assert!(rep
        .conflicts
        .iter()
        .all(|c| c.code == RejectionCode::RestoreExternalModified));
    assert_eq!(fs::read(ws_root.join("modify.txt")).unwrap(), b"RACE-WRITE-EDITED");
    assert_eq!(fs::read(ws_root.join("created.txt")).unwrap(), b"RACE-DELETE-EDITED");
    assert_eq!(fs::read(ws_root.join("ok.txt")).unwrap(), b"ok-v1");
}

#[tokio::test]
async fn store_close_and_reopen_repeats_ops_without_uid_collision_and_handoff_is_cow() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-reopen-uid".to_string());
    let workspace_id = WorkspaceId("ws-reopen-uid".to_string());

    {
        let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

        let backend = Arc::new(RecordingBackend::new(
            RequestCapabilities::native_api(200_000),
            vec![],
        ));
        let tools = Arc::new(ScriptedToolRunner::new(vec![]));
        let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

    // 真实关闭 Store 后重开同一数据库文件，再执行回合、Pin、Handoff、Squash 不冲突！
    let store2 = Arc::new(Store::open(StoreConfig::new(tmp.path().join("store"))).unwrap());
    let reconstructed = reconstruct_session_context_from_events(&store2, &session_id).unwrap();
    let backend2 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools2 = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

    // 写时复制校验：事务失败时不得污染在线 TowerEngine 与 window_messages！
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
async fn context_revert_after_handoff_and_squash_restores_target_dialogue() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-ctx-revert".to_string());
    let workspace_id = WorkspaceId("ws-ctx-revert".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Turn 1 -> cp1
    handle
        .submit_turn(TurnRequest::new("First turn dialogue marker"))
        .await
        .unwrap();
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
        !handle
            .context_snapshot()
            .await
            .unwrap()
            .tower_state
            .notes
            .iter()
            .any(|n| n.id == "note-after-cp1"),
        "post-target note must be excluded"
    );

    // 再执行 Squash 折叠后回退到回退前/目标检查点 cp1：同样恢复第一轮对话，去掉 SystemSquash！
    record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "x.txt", "create", None, Some(b"v1"), 1, true,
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
    assert!(!rev2
        .active_messages
        .iter()
        .any(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. }))));

    handle.shutdown().await.unwrap();

    let restarted = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(restarted.window_messages, rev2.active_messages);
}

#[tokio::test]
async fn two_consecutive_skeletal_handoffs_retain_turn1_skeletal_history() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-two-handoffs".to_string());
    let workspace_id = WorkspaceId("ws-two-handoffs".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle
        .submit_turn(TurnRequest::new("TURN1_RETAINED_ANCHOR"))
        .await
        .unwrap();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();

    handle
        .submit_turn(TurnRequest::new("TURN2_INCREMENTAL_MSG"))
        .await
        .unwrap();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();

    let snap = handle.context_snapshot().await.unwrap();
    let joined_recent = serde_json::to_string(&snap.tower_state.recent_skeletal_history).unwrap();
    assert!(
        joined_recent.contains("TURN1_RETAINED_ANCHOR"),
        "second handoff must merge base recent_skeletal_history instead of losing turn 1"
    );
    assert!(joined_recent.contains("TURN2_INCREMENTAL_MSG"));
    handle.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(
        reconstructed.tower_state.recent_skeletal_history,
        snap.tower_state.recent_skeletal_history
    );
}

#[tokio::test]
async fn actor_handoff_uses_uncached_plus_cache_read_excluding_output() {
    let session_id = SessionId("sess-handoff-usage".to_string());
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(100_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta {
                    text: "Cached turn answer".to_string(),
                },
                ModelEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: 5_000,
                        output_tokens: 1_000,
                        cache_read_tokens: 90_000,
                        cache_write_tokens: 0,
                        reasoning_tokens: None,
                        cache_write_known: false,
                        cache_write_5m_tokens: None,
                        cache_write_1h_tokens: None,
                        quota_bucket_id: None,
                    },
                },
                ModelEvent::Finished {
                    finish_reason: "stop".to_string(),
                    native_finish_reason: None,
                },
            ],
        }],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_context_config(
            test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true),
        );
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    let out = handle.submit_turn(TurnRequest::new("Check cached window")).await.unwrap();
    assert_eq!(
        out.handoff_decision.as_ref().map(|d| d.action),
        Some(HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold,
        })
    );
    assert_eq!(out.epoch_no, 2);
    assert_eq!(handle.context_snapshot().await.unwrap().epoch_no, 2);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn normal_turns_with_note_and_hot_file_are_prefix_identical_after_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-restart-parity".to_string());
    let workspace_id = WorkspaceId("ws-restart-parity".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend1 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta {
                    text: r#"Implemented parser.
<note kind="progress" task="t1" status="active">Parser done</note>"#.to_string(),
                },
                ModelEvent::Finished {
                    finish_reason: "stop".to_string(),
                    native_finish_reason: None,
                },
            ],
        }],
    ));
    let tools1 = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg1 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let h1 = SessionActorHandle::spawn(cfg1, backend1, tools1).unwrap();

    h1.submit_turn(TurnRequest::new("Turn 1 normal")).await.unwrap();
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
    h1.upsert_hot_file(HotFileEntry {
        path_display: "src/lib.rs".to_string(),
        rev_short: "abc12345".to_string(),
        last_touched_seq: 1,
        is_pinned: false,
    })
    .await
    .unwrap();

    let online_assembled = h1.assemble_current_context(vec![], vec![]).await.unwrap();
    let online_snap = h1.context_snapshot().await.unwrap();
    h1.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    let backend2 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools2 = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()))
        .with_reconstructed_context(reconstructed);
    let h2 = SessionActorHandle::spawn(cfg2, backend2, tools2).unwrap();

    let restarted_assembled = h2.assemble_current_context(vec![], vec![]).await.unwrap();
    let restarted_snap = h2.context_snapshot().await.unwrap();
    assert_eq!(
        restarted_assembled.prefix_blob.blake3,
        online_assembled.prefix_blob.blake3
    );
    assert_eq!(
        restarted_assembled.canonical_blob.blake3,
        online_assembled.canonical_blob.blake3
    );
    assert_eq!(restarted_snap.tower_state.notes, online_snap.tower_state.notes);
    assert_eq!(restarted_snap.tower_state.hot_files, online_snap.tower_state.hot_files);
    assert_eq!(restarted_snap.tower_state.sealed_layer3_text, online_snap.tower_state.sealed_layer3_text);

    h2.shutdown().await.unwrap();
}

#[tokio::test]
async fn revert_preserves_consistent_checkpoint_list_and_active_across_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-cp-parity".to_string());
    let workspace_id = WorkspaceId("ws-cp-parity".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
    assert_eq!(
        online_snap.active_checkpoint_id,
        rev.new_checkpoint.as_ref().map(|c| c.checkpoint_id.clone())
    );
    handle.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.checkpoints, online_snap.checkpoints);
    assert_eq!(reconstructed.active_checkpoint_id, online_snap.active_checkpoint_id);
}

#[tokio::test]
async fn manual_compact_respects_real_writes_and_preflight_status() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-manual-compact-gate".to_string());
    let workspace_id = WorkspaceId("ws-manual-compact-gate".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 1 readonly".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 2 edited".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 3 readonly follow-up".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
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
                    ModelEvent::Finished {
                        finish_reason: "tool_calls".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 4 compile failed".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![ToolExecResult {
        output: "compile failed".to_string(),
        is_error: false,
        applied_file_changes: 1,
        squash_requested: false,
        tracked_op_succeeded: true,
        preflight_status: Some(PreflightCompileStatus::Failed),
        slump_signal: None,
    }]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
        &store, &workspace_id, &session_id, &ws_root, "src.rs", "create", None, Some(b"fn ok() {}"), 1, true,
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Pinned baseline")).await.unwrap();
    let snap1 = handle.context_snapshot().await.unwrap();
    let cp1 = snap1.active_checkpoint_id.clone().unwrap();
    handle
        .toggle_pin(PinTargetKind::Message, snap1.window_messages[0].id.0.clone(), true)
        .await
        .unwrap();

    let assembled_before = handle.assemble_current_context(vec![], vec![]).await.unwrap();
    let snap_before = handle.context_snapshot().await.unwrap();

    record_disk_and_store_write(
        &store, &workspace_id, &session_id, &ws_root, "f.rs", "create", None, Some(b"pub fn f() {}"), 1, true,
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
    let assembled_after = handle.assemble_current_context(vec![], vec![]).await.unwrap();

    assert_eq!(snap_after.epoch_no, snap_before.epoch_no);
    assert_eq!(
        snap_after.tower_state.sealed_layer3_text,
        snap_before.tower_state.sealed_layer3_text
    );
    assert_eq!(
        assembled_after.prefix_blob.blake3,
        assembled_before.prefix_blob.blake3
    );

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tower_state, snap_after.tower_state);

    // 若明确请求 rebuild_layer3 = true，则推进新 epoch 并原子持久化同一状态
    let rebuilt_out = execute_store_rewind_squash(
        &store,
        &StoreRewindSquashRequest {
            session_id: session_id.clone(),
            squash_input: harness_context::RewindSquashInput {
                features: HarnessFeatures::default(),
                capabilities: RequestCapabilities::native_api(200_000),
                tx_start_checkpoint_id: Some(cp1.clone()),
                tx_start_through_seq: snap1.checkpoints[0].through_seq,
                tx_start_native_ref: None,
                from_seq: snap1.checkpoints[0].through_seq + 1,
                through_seq: snap_after.window_messages.last().map(|m| m.seq).unwrap_or(0),
                has_applied_file_writes: true,
                explicit_squash_requested: true,
                preflight_status: harness_context::PreflightGateStatus::Passed,
                rationales: vec![],
                file_diffs: vec![],
                window_messages: snap_after.window_messages.clone(),
            },
            tower_state: snap_after.tower_state.clone(),
            file_change_cut: 0,
            rebuild_layer3: true,
            features: HarnessFeatures::default(),
        },
    )
    .unwrap();
    let after_rebuild = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(after_rebuild.tower_state.epoch_no, snap_before.epoch_no + 1);
    assert_eq!(Some(after_rebuild.tower_state), rebuilt_out.new_tower_state);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn exploration_crossing_threshold_binds_pre_exploration_checkpoint_as_tx_start() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-tx-start-prior".to_string());
    let workspace_id = WorkspaceId("ws-tx-start-prior".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let big_tool_output = "explore-chunk ".repeat(1_200); // > 2,500 exploration tokens
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            // Turn 1: baseline (cp1)
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Baseline ready.".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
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
                    ModelEvent::Finished {
                        finish_reason: "tool_calls".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Finished exploring.".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![
        ToolExecResult::ok_readonly(big_tool_output),
    ]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
async fn pre_request_cache_ttl_expiration_triggers_skeletal_handoff() {
    let clock = Arc::new(ManualClock::new(1_000_000));
    let session_id = SessionId("sess-cache-ttl".to_string());
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300), // cache_ttl_secs = 300
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 1 cached response".to_string(),
                    },
                    ModelEvent::Usage {
                        usage: TokenUsage {
                            input_tokens: 30_000, // 30% > 25% cache_expiry_handoff_ratio, < 50% hint
                            output_tokens: 500,
                            cache_read_tokens: 0,
                            cache_write_tokens: 0,
                            reasoning_tokens: None,
                            cache_write_known: true,
                            cache_write_5m_tokens: None,
                            cache_write_1h_tokens: None,
                            quota_bucket_id: None,
                        },
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta {
                        text: "Turn 2 after cache ttl handoff".to_string(),
                    },
                    ModelEvent::Finished {
                        finish_reason: "stop".to_string(),
                        native_finish_reason: None,
                    },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_context_config(
            test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true),
        )
        .with_clock(Arc::clone(&clock) as Arc<dyn harness_runtime::Clock>);
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    let t1 = handle.submit_turn(TurnRequest::new("Turn 1")).await.unwrap();
    assert_eq!(t1.epoch_no, 1);
    assert_eq!(t1.handoff_decision.as_ref().map(|d| d.action), Some(HandoffAction::None));

    // 空闲超过 300s TTL，下次提交请求在组装前必须触发 CacheExpired 抽骨换窗！
    clock.advance_ms(301_000);
    let t2 = handle.submit_turn(TurnRequest::new("Turn 2 after idle")).await.unwrap();
    assert_eq!(t2.epoch_no, 2);
    assert_eq!(
        t2.handoff_decision.as_ref().map(|d| d.action),
        Some(HandoffAction::ForceHandoff {
            reason: HandoffReason::CacheExpired,
        })
    );
    let snap2 = handle.context_snapshot().await.unwrap();
    let layer3 = snap2
        .tower_state
        .sealed_layer3_text
        .as_deref()
        .expect("Turn 2 epoch must have sealed Layer 3");
    let reqs = backend.requests();
    assert!(
        reqs[1].system_layers.iter().any(|l| l.contains(layer3)),
        "Turn 2 request must be assembled in the new handoff epoch with Layer 3"
    );

    handle.shutdown().await.unwrap();
}
