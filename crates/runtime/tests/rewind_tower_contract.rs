use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_core::Stream;
use harness_context::{
    estimate_tokens, HandoffAction, HotFileEntry, LedgerNoteEntry,
};
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    reconstruct_session_context_from_events, ActorCompactRequest, ActorRevertRequest,
    ContextAssemblyConfig, ContextRevertMode, RevertTarget, RuntimeBackend, SessionActorConfig,
    SessionActorHandle, TierRouterConfig, ToolExecResult, ToolRunner, TurnRequest,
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
                            input_tokens: 51_000,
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
                            input_tokens: 52_000,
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
