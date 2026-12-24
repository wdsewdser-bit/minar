use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures_core::Stream;
use harness_context::{estimate_tokens, HandoffAction, HandoffReason, HotFileEntry, LedgerNoteEntry, SquashOutcome};
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    execute_store_pin_toggle, execute_store_revert_with_hook, execute_store_rewind_squash,
    execute_store_skeletal_handoff, reconstruct_session_context_from_events, ActorCompactRequest, ActorRevertRequest,
    ContextAssemblyConfig, ContextRevertMode, ManualClock, RestoreApplyHook, RevertRequest, RevertTarget,
    RuntimeBackend, SessionActorConfig, SessionActorHandle, StoreRewindSquashRequest, TierRouterConfig, ToolExecResult,
    ToolRunner, TowerEngine, TurnRequest, WindowUsageSource,
};
use harness_store::{
    CompletePreparedFileChangeRequest, CreateSessionRequest, RecordFileChangeRequest, Store, StoreConfig, StoreError,
};
use harness_types::events::{Block, PinTargetKind, PreflightCompileStatus, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{
    CallId, ChangeId, EventId, HarnessFeatures, ModelEvent, ModelPoolItem, PreparedRequest, ProviderError, ProviderId,
    RejectionCode, RequestCapabilities, SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget, TokenUsage,
    WorkspaceId,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[path = "cases/request_bytes.rs"]
mod request_bytes;
#[path = "cases/rewind_squash_cost.rs"]
mod rewind_squash_cost;
#[path = "cases/turn_window.rs"]
mod turn_window;

// cpA -> cpB -> both(cpA) -> both(cpB) 必须在副作用前拒绝 / Reject an undone forward file branch before any side effects.
#[tokio::test]
async fn w17_r1_file_revert_then_old_future_checkpoint_is_rejected_atomically() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("r1-files");
    let wid = WorkspaceId::new("r1-files-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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

// 连续省略目标的 Claude 挤压复用第一个已封口的原生基点。
#[tokio::test]
async fn w17_r1_consecutive_implicit_claude_squash_reuses_sealed_basis() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("r1-native");
    let wid = WorkspaceId::new("r1-native-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(RecordingBackend::new(caps, vec![]));
    let config = || {
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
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
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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

#[test]
fn tower_chapter_keeps_opening_and_final_conclusion() {
    use harness_types::{events::Provenance, Block, Message, MessageId, Role};
    let seqs = (1..=8).collect::<Vec<u64>>();
    let messages = seqs
        .iter()
        .map(|&seq| Message {
            id: MessageId::new(format!("msg-{seq}")),
            seq,
            role: Role::Assistant,
            blocks: vec![Block::Text { text: format!("part-{seq} {}", "字".repeat(100)) }],
            extracted_notes: vec![],
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::CoreSynthetic,
            is_pinned: false,
            complete: true,
            native_items: vec![],
        })
        .collect::<Vec<_>>();
    let card = harness_context::compress_messages_to_chapter_card("test", &messages, &seqs).unwrap();
    assert!(card.outcome_summary.contains("part-1") && card.outcome_summary.contains("part-8"));
}

#[test]
fn tower_prefix_and_catalog_are_locked_until_next_epoch() {
    let mut engine = TowerEngine::new(Default::default());
    let features = HarnessFeatures::default();
    let caps = RequestCapabilities::native_api(300);
    let first = engine.assemble_request(&features, &caps, &[], &[], &[], true);
    let tools = [json!({"name":"new_tool","input_schema":{"type":"object"}})];
    let skills = ["new_skill".to_owned()];
    let second = engine.assemble_request_with_mcp(&features, &caps, &[], &[], &[], false, &tools, &skills);
    // Standing layers are locked within an epoch; the live tool catalog is not.
    assert_eq!(first.system_layers, second.system_layers);
    assert_ne!(first.tools_schema, second.tools_schema);
    engine.state_mut().epoch_no += 1;
    let next = engine.assemble_request_with_mcp(&features, &caps, &[], &[], &[], false, &tools, &skills);
    assert_ne!(first.prefix_blob, next.prefix_blob);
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
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(RecordingBackend::new(caps, vec![]));
    let config = || {
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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
    Box::pin(VecStream { items: events.into() })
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
        Self { caps, steps: Mutex::new(steps.into()), recorded_requests: Mutex::new(Vec::new()) }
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
                ModelEvent::TextDelta { text: "default-ok".to_string() },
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
        Self { results: Mutex::new(results.into()) }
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
        let res = self.results.lock().unwrap().pop_front().unwrap_or_else(|| ToolExecResult::ok_readonly("ok"));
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

#[test]
fn rebuild_preserves_failed_preflight_on_sealed_checkpoint() {
    use harness_runtime::rewind::{persist_turn_commit, StoreTurnCommitRequest};
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("preflight-rebuild");
    let store = init_store_and_session(tmp.path(), &root, &sid, &WorkspaceId::new("preflight-ws"));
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
    let store = init_store_and_session(tmp.path(), &root, &sid, &WorkspaceId::new("packed-ws"));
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
fn a_new_note_restores_its_packed_evidence_in_the_same_transaction() {
    use harness_runtime::rewind::execute_store_record_note;
    use harness_store::part_compaction::compact_run;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("evidence");
    let store = init_store_and_session(tmp.path(), &root, &sid, &WorkspaceId::new("evidence-ws"));
    store.write_with(|tx, _| {
        tx.execute_batch(r#"INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json) VALUES
            ('evidence-a','evidence',2,'message.part',1,2,'r','{"text":"中"}'),
            ('evidence-b','evidence',3,'message.part',1,3,'r','{"text":"🙂"}'),
            ('evidence-done','evidence',4,'run.finished',1,4,'r','{}');
            UPDATE stream SET last_seq=4 WHERE id='evidence';"#)?;
        assert_eq!(compact_run(tx, "evidence", "r")?, 1);
        tx.execute_batch("CREATE TEMP TRIGGER fail_note BEFORE INSERT ON ledger_note BEGIN SELECT RAISE(ABORT,'test note failure'); END;")?;
        Ok(())
    }).unwrap();
    let note = LedgerNoteEntry {
        id: "ref".into(),
        kind: "progress".into(),
        task_key: None,
        status: None,
        content: "retain evidence".into(),
        evidence_seq: Some(2),
        is_pinned: false,
    };
    let read = || {
        store.read_with(|c| Ok(c.query_row("SELECT count(*) FROM ledger_note n JOIN event e ON e.stream_id=n.session_id AND e.seq=n.evidence_seq WHERE n.id='ref' AND e.event_id='evidence-a' AND json_extract(e.payload_json,'$.text')='中'",[],|r|r.get::<_,u64>(0))?)).unwrap()
    };
    assert!(execute_store_record_note(&store, &sid, &note).is_err());
    assert_eq!(
        store
            .read_with(|c| Ok(
                c.query_row("SELECT count(*) FROM event WHERE event_id='evidence-a'", [], |r| r.get::<_, u64>(0))?
            ))
            .unwrap(),
        0
    );
    store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_note")?;
            Ok(())
        })
        .unwrap();
    execute_store_record_note(&store, &sid, &note).unwrap();
    assert_eq!(read(), 1);
    assert_eq!(store.write_with(|tx, _| compact_run(tx, "evidence", "r")).unwrap(), 0);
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

    let cfg = SessionActorConfig::new(session_id.clone(), features.clone(), test_router_config(&session_id))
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
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let clean_path = ws_root.join("clean.txt");
    let dirty_path = ws_root.join("dirty.txt");
    fs::write(&clean_path, b"clean-v1").unwrap();
    fs::write(&dirty_path, b"dirty-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

#[test]
fn chapter_replay_deduplicates_ranges_not_labels() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let sid = SessionId::new("chapter-replay");
    let wid = WorkspaceId::new("chapter-replay-ws");
    let store = init_store_and_session(tmp.path(), &ws_root, &sid, &wid);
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

    // 永久 Pin 第一条消息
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
        reconstructed.tower_state.pinned_items.iter().any(|p| p.kind == "message" && p.id == first_user_msg_id),
        "pinned message must reconstruct across restart"
    );
    assert!(
        reconstructed.tower_state.notes.iter().any(|n| n.content.contains("Lock Layer 3 prefix per epoch")),
        "inline note must reconstruct across restart"
    );

    let backend2 = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
    handle.toggle_pin(PinTargetKind::FileSlice, "crates/runtime/src/rewind.rs:1-40", true).await.unwrap();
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
    handle.toggle_pin(PinTargetKind::Note, "note-perm-1", true).await.unwrap();

    // Turn 1
    let t1 = handle.submit_turn(TurnRequest::new("First question with locked epoch prefix")).await.unwrap();
    let msg1_id = handle.context_snapshot().await.unwrap().window_messages[0].id.0.clone();
    handle.toggle_pin(PinTargetKind::Message, &msg1_id, true).await.unwrap();

    // 同输入多次 assemble_current_context：100% 字节确定性
    let a1 = handle.assemble_current_context(vec![], vec![]).await.unwrap();
    let a2 = handle.assemble_current_context(vec![], vec![]).await.unwrap();
    assert_eq!(a1.canonical_blob, a2.canonical_blob);
    assert_eq!(a1.prefix_blob.blake3, a2.prefix_blob.blake3);
    assert!(a1.budget.layer3_within_cap);
    assert!(a1.budget.layer3_cap_tokens <= 15_000);
    assert!(
        estimate_tokens(a1.system_layers.get(2).map(String::as_str).unwrap_or("")) <= 15_000,
        "Layer 3 skeletal tower must respect 15k ceiling"
    );

    // Turn 2（同纪元）：前缀缓存 BLAKE3 必须与 Turn 1 完全一致！
    let t2 = handle.submit_turn(TurnRequest::new("Second question in same epoch")).await.unwrap();
    assert_eq!(t1.epoch_no, t2.epoch_no);
    assert_eq!(t1.prefix_blake3, t2.prefix_blake3, "within an epoch, prefix_blake3 must remain byte-identical");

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
    let post_handoff_assembled = handle.assemble_current_context(vec![], vec![]).await.unwrap();
    let layer3 = post_handoff_assembled.system_layers.get(2).expect("layer3 must exist");
    assert!(layer3.contains("First question with locked epoch prefix"));
    assert!(layer3.contains("crates/runtime/src/rewind.rs:1-40"));
    assert!(layer3.contains("Always check external BLAKE3 before restore"));
    assert!(handoff.handoff_result.as_ref().unwrap().new_chapter_card.as_ref().map(|c| c.start_seq).unwrap_or(0) >= 1);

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
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(ws_root.join(name), format!("{name}-v1")).unwrap();
    }

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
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

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    let phase_of = |key: &str| reconstructed.file_changes.iter().find(|c| c.path_key == key).unwrap().phase;
    assert_eq!(phase_of("a.txt"), harness_types::events::FileChangePhase::Restored);
    assert_eq!(phase_of("b.txt"), harness_types::events::FileChangePhase::Applied);
    assert_eq!(phase_of("c.txt"), harness_types::events::FileChangePhase::Applied);
}

#[test]
fn revert_conflicts_on_interleaved_parent_and_child_journals() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("chain-parent");
    let wid = WorkspaceId::new("chain-workspace");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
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
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    fs::write(ws_root.join("modify.txt"), b"modify-v1").unwrap();
    fs::write(ws_root.join("ok.txt"), b"ok-v1").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

fn interrupted_attempt(text: &str, error: ProviderError) -> harness_runtime::FakeStepScript {
    harness_runtime::FakeStepScript::from_events(vec![
        Ok(ModelEvent::TextDelta { text: text.into() }),
        Ok(ModelEvent::ToolCall { call_id: CallId::new("unfinished"), name: "write".into(), input: json!({}) }),
        Err(error),
    ])
}

fn stream_reset() -> ProviderError {
    ProviderError::Transport { message: "error decoding response body".into(), retryable: true }
}

#[tokio::test(start_paused = true)]
async fn interrupted_api_turn_keeps_completed_tools_and_last_text_in_next_request() {
    use harness_runtime::{FakeBackend, FakeStepScript, FakeToolRunner};
    for status in [RunStatus::Failed, RunStatus::Cancelled] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let sid = SessionId::new("interrupted");
        let wid = WorkspaceId::new("interrupted-ws");
        let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)));
        let mut step = FakeStepScript::tool_calls(vec![(CallId::new("done"), "read".into(), json!({"path":"a"}))]);
        step.events.insert(0, Ok(ModelEvent::TextDelta { text: "before tool".into() }));
        backend.push_script(step);
        if status == RunStatus::Failed {
            backend.push_scripts([
                interrupted_attempt("discard one", stream_reset()),
                interrupted_attempt("discard two", stream_reset()),
                interrupted_attempt("visible tail", stream_reset()),
            ]);
        } else {
            backend.push_script(interrupted_attempt("visible tail", ProviderError::Cancelled));
        }
        backend.push_script(FakeStepScript::text("resumed"));
        let tools = Arc::new(FakeToolRunner::new());
        tools.push_result(ToolExecResult::ok_readonly("stored result"));
        let spawn = |restored| {
            let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
                .with_store(store.clone())
                .with_workspace(wid.clone(), root.clone())
                .with_context_config(test_context_config(200_000, ContextLimits::default()));
            let cfg = if let Some(snapshot) = restored {
                cfg.with_reconstructed_context(snapshot).with_initial_run_seq(2)
            } else {
                cfg
            };
            SessionActorHandle::spawn(cfg, backend.clone(), tools.clone()).unwrap()
        };
        let actor = spawn(None);
        let first = actor.submit_turn(TurnRequest::new("original request")).await.unwrap();
        assert_eq!(first.status, status);
        assert_eq!(first.assistant_text, "before tool\nvisible tail");
        assert_eq!(tools.executed_calls().len(), 1);
        let live = actor.context_snapshot().await.unwrap();
        let restored = reconstruct_session_context_from_events(&store, &sid).unwrap();
        assert_eq!(live.window_messages, restored.window_messages);
        assert!(!live.window_messages.last().unwrap().complete);
        let actor = if status == RunStatus::Failed {
            actor.shutdown().await.unwrap();
            spawn(Some(restored))
        } else {
            actor
        };
        let second = actor.submit_turn(TurnRequest::new("1")).await.unwrap();
        assert_eq!(second.assistant_text, "resumed");
        let request = backend.recorded_requests().pop().unwrap();
        let blocks: Vec<_> = request.messages.iter().flat_map(|m| &m.blocks).collect();
        for expected in ["original request", "before tool", "visible tail"] {
            assert_eq!(
                blocks.iter().filter(|b| matches!(b, Block::Text { text } if text == expected)).count(),
                1,
                "{status:?}: {expected}: {blocks:?}"
            );
        }
        assert_eq!(
            blocks.iter().filter(|b| matches!(b, Block::ToolUse { call_id, .. } if call_id.as_str() == "done")).count(),
            1
        );
        assert_eq!(
            blocks
                .iter()
                .filter(|b| matches!(b, Block::ToolResult { call_id, content, is_error: false, .. }
            if call_id.as_str() == "done" && content == "stored result"))
                .count(),
            1
        );
        let sent = serde_json::to_string(&request.messages).unwrap();
        assert!(!sent.contains("unfinished") && !sent.contains("discard "));
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_api_step_retries_without_repeating_tools_or_replaying_bridge() {
    use harness_runtime::{FakeBackend, FakeStepScript, FakeToolRunner, InputBoundary};
    for boundary in [InputBoundary::Api, InputBoundary::ClaudeSdk, InputBoundary::NextTurn] {
        let sid = SessionId::new("stream-retry");
        let backend =
            Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)).with_input_boundary(boundary));
        backend.push_scripts([
            FakeStepScript::tool_calls(vec![(CallId::new("done"), "read".into(), json!({}))]),
            interrupted_attempt("discard this", stream_reset()),
            FakeStepScript::text("fresh answer"),
        ]);
        let tools = Arc::new(FakeToolRunner::new());
        tools.push_result(ToolExecResult::ok_readonly("read once"));
        let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid));
        let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools.clone()).unwrap();
        let started = tokio::time::Instant::now();
        let result = actor.submit_turn(TurnRequest::new("test")).await.unwrap();
        let requests = backend.recorded_requests();
        assert_eq!(tools.executed_calls().len(), 1);
        if boundary == InputBoundary::Api {
            assert_eq!(result.status, RunStatus::Succeeded);
            assert_eq!(result.assistant_text, "fresh answer");
            assert_eq!(result.steps_executed, 2);
            assert!(started.elapsed() >= std::time::Duration::from_millis(250));
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1].messages, requests[2].messages);
        } else {
            assert_eq!(result.status, RunStatus::Failed);
            assert_eq!(requests.len(), 2);
        }
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn cancelled_turn_keeps_user_input_in_context_online_and_after_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-cancelled-input".to_string());
    let workspace_id = WorkspaceId("ws-cancelled-input".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    let backend = Arc::new(harness_runtime::FakeBackend::new(RequestCapabilities::native_api(200_000)));
    backend.push_scripts([
        harness_runtime::FakeStepScript::text_with_cache_read("seed reply", 10_000),
        harness_runtime::FakeStepScript::error(ProviderError::Cancelled),
        harness_runtime::FakeStepScript::text("done"),
    ]);
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    handle.submit_turn(TurnRequest::new("seed input")).await.unwrap();
    let seed = handle.context_snapshot().await.unwrap();
    assert!(seed.last_canonical_input_usage.is_some());

    let first = handle.submit_turn(TurnRequest::new("original task")).await.unwrap();
    assert_eq!(first.status, RunStatus::Cancelled);
    let roles = |messages: &[harness_types::Message]| messages.iter().map(|m| m.role).collect::<Vec<_>>();
    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(
        roles(&online.window_messages[seed.window_messages.len()..]),
        vec![harness_types::Role::User, harness_types::Role::Assistant]
    );
    assert_eq!(online.last_canonical_input_usage, seed.last_canonical_input_usage);
    let restored = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(restored.window_messages, online.window_messages);
    assert_eq!(restored.last_canonical_input_usage, online.last_canonical_input_usage);

    handle.submit_turn(TurnRequest::new("continue")).await.unwrap();
    let request = backend.recorded_requests().pop().unwrap();
    let sent = serde_json::to_string(&request.messages).unwrap();
    assert_eq!(sent.matches("original task").count(), 1);
    // 取消的输入与新输入之间必须隔着助手消息 / An assistant message must separate the cancelled input from the new one.
    let old =
        request.messages.iter().position(|m| serde_json::to_string(m).unwrap().contains("original task")).unwrap();
    assert_eq!(request.messages[old + 1].role, harness_types::Role::Assistant);
    handle.shutdown().await.unwrap();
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

        let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
        let tools = Arc::new(ScriptedToolRunner::new(vec![]));
        let cfg =
            SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
    let backend2 = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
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

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
async fn two_consecutive_skeletal_handoffs_retain_turn1_skeletal_history() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-two-handoffs".to_string());
    let workspace_id = WorkspaceId("ws-two-handoffs".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("TURN1_RETAINED_ANCHOR")).await.unwrap();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();

    handle.submit_turn(TurnRequest::new("TURN2_INCREMENTAL_MSG")).await.unwrap();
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
    assert_eq!(reconstructed.tower_state.recent_skeletal_history, snap.tower_state.recent_skeletal_history);
}

#[tokio::test]
async fn actor_handoff_uses_uncached_plus_cache_read_excluding_output() {
    let session_id = SessionId("sess-handoff-usage".to_string());
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(100_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "Cached turn answer".to_string() },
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
                        cache_write_30m_tokens: None,
                        cache_write_12h_tokens: None,
                        quota_bucket_id: None,
                    },
                },
                ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
            ],
        }],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    let out = handle.submit_turn(TurnRequest::new("Check cached window")).await.unwrap();
    assert_eq!(
        out.handoff_decision.as_ref().map(|d| d.action),
        Some(HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold })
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
<note kind="progress" task="t1" status="active">Parser done</note>"#
                        .to_string(),
                },
                ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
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
    let backend2 = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools2 = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()))
        .with_reconstructed_context(reconstructed);
    let h2 = SessionActorHandle::spawn(cfg2, backend2, tools2).unwrap();

    let restarted_assembled = h2.assemble_current_context(vec![], vec![]).await.unwrap();
    let restarted_snap = h2.context_snapshot().await.unwrap();
    assert_eq!(restarted_assembled.prefix_blob.blake3, online_assembled.prefix_blob.blake3);
    assert_eq!(restarted_assembled.canonical_blob.blake3, online_assembled.canonical_blob.blake3);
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

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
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
    assert_eq!(online_snap.active_checkpoint_id, rev.new_checkpoint.as_ref().map(|c| c.checkpoint_id.clone()));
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Pinned baseline")).await.unwrap();
    let snap1 = handle.context_snapshot().await.unwrap();
    let cp1 = snap1.active_checkpoint_id.clone().unwrap();
    handle.toggle_pin(PinTargetKind::Message, snap1.window_messages[0].id.0.clone(), true).await.unwrap();

    let assembled_before = handle.assemble_current_context(vec![], vec![]).await.unwrap();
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
    let assembled_after = handle.assemble_current_context(vec![], vec![]).await.unwrap();

    assert_eq!(snap_after.epoch_no, snap_before.epoch_no);
    assert_eq!(snap_after.tower_state.sealed_layer3_text, snap_before.tower_state.sealed_layer3_text);
    assert_eq!(assembled_after.prefix_blob.blake3, assembled_before.prefix_blob.blake3);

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
async fn anchorless_cancellation_does_not_replace_tx_start_for_default_rewind_squash() {
    use harness_runtime::{FakeBackend, FakeStepScript};
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let sid = SessionId::new("cancelled-native-anchor");
    let wid = WorkspaceId::new("cancelled-native-anchor-ws");
    let store = init_store_and_session(tmp.path(), &ws_root, &sid, &wid);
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
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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
    let store = init_store_and_session(tmp.path(), &ws_root, &sid, &wid);
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(200_000)));
    backend.push_scripts([
        FakeStepScript::text("seed reply"),
        FakeStepScript::error(ProviderError::Cancelled),
        FakeStepScript {
            events: vec![Ok(ModelEvent::ReasoningDelta { text: "exploration ".repeat(3_000) })],
            ..FakeStepScript::text("unused")
        },
    ]);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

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
                    ModelEvent::TextDelta { text: "Turn 1 cached response".to_string() },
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
                            cache_write_30m_tokens: None,
                            cache_write_12h_tokens: None,
                            quota_bucket_id: None,
                        },
                    },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Turn 2 after cache ttl handoff".to_string() },
                    ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true))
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
        Some(HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired })
    );
    let snap2 = handle.context_snapshot().await.unwrap();
    let layer3 = snap2.tower_state.sealed_layer3_text.as_deref().expect("Turn 2 epoch must have sealed Layer 3");
    let reqs = backend.requests();
    assert!(
        reqs[1].system_layers.iter().any(|l| l.contains(layer3)),
        "Turn 2 request must be assembled in the new handoff epoch with Layer 3"
    );

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn pre_request_cache_expiry_only_uses_known_positive_ttl() {
    for (ttl_secs, input_tokens, idle_ms, expect_expiry) in [
        (0, 64_000, 999, false),
        (0, 64_000, 1_000, false),
        (0, 64_000, 301_000, false),
        (300, 63_999, 301_000, false),
        (300, 64_000, 300_000, false),
        (300, 64_000, 301_000, true),
    ] {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let sid = SessionId::new("cache-ttl-boundary");
        // Native response adapter without in-window stripping, like OAuth.
        let mut caps = RequestCapabilities::native_api(ttl_secs);
        caps.can_strip_thinking_in_window = false;
        caps.rewind_available = false;
        let backend = Arc::new(RecordingBackend::new(
            caps,
            vec![ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Cached reply".into() },
                    ModelEvent::Usage { usage: TokenUsage { input_tokens, ..Default::default() } },
                    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
                ],
            }],
        ));
        let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
            .with_context_config(
                test_context_config(500_000, ContextLimits::default()).with_auto_handoff_on_force(true),
            )
            .with_clock(clock.clone());
        let handle =
            SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

        let first = handle.submit_turn(TurnRequest::new("Before idle")).await.unwrap();
        let snap = handle.context_snapshot().await.unwrap();
        assert_eq!(snap.effective_window_tokens, input_tokens);
        assert_eq!(first.handoff_decision.unwrap().effective_limit, 256_000);

        clock.advance_ms(idle_ms);
        let next = handle.submit_turn(TurnRequest::new("After idle")).await.unwrap();
        let expected = if expect_expiry {
            HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired }
        } else {
            HandoffAction::None
        };
        let case = (ttl_secs, input_tokens, idle_ms);
        assert_eq!(next.handoff_decision.map(|d| d.action), Some(expected), "case {case:?}");
        assert_eq!(next.epoch_no, first.epoch_no + u64::from(expect_expiry), "case {case:?}");
        let reqs = backend.requests();
        assert_eq!(reqs.len(), 2);
        if !expect_expiry {
            assert!(
                reqs[1]
                    .messages
                    .iter()
                    .any(|m| m.blocks.iter().any(|b| matches!(b, Block::Text { text } if text == "Cached reply"))),
                "ordinary continuation must retain the prior assistant message, case {case:?}"
            );
        }
        handle.shutdown().await.unwrap();
    }
}

#[test]
fn unknown_cache_ttl_does_not_disable_token_or_byte_handoff() {
    let mut engine = TowerEngine::new(test_context_config(500_000, ContextLimits::default()));
    let features = HarnessFeatures::default();
    let caps = RequestCapabilities::native_api(0);
    let forced = HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold };
    assert_eq!(engine.evaluate_handoff(230_400, &features, &caps, Some(1)).action, forced);

    let byte_cap = 20 * 1024 * 1024;
    engine.update_model_context(Some(500_000), byte_cap - 1);
    assert_eq!(engine.evaluate_handoff(0, &features, &caps, Some(1)).action, HandoffAction::None);
    engine.update_model_context(Some(500_000), byte_cap);
    assert_eq!(engine.evaluate_handoff(0, &features, &caps, Some(1)).action, forced);
}

#[tokio::test]
async fn both_revert_tx_commit_failure_compensates_disk_back_to_pre_revert_state() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-revert-comp".to_string());
    let workspace_id = WorkspaceId("ws-revert-comp".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    // 1. 先跑 Turn 0 拿到基线检查点 cp0（此时磁盘上已有 a.txt=orig 与 c.txt=c-orig，尚无 b.txt）
    fs::write(ws_root.join("a.txt"), b"v1-original").unwrap();
    fs::write(ws_root.join("c.txt"), b"c-original").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp0 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // Turn 1 期间 agent：覆写 a.txt，新建 b.txt，删除 c.txt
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

    // 2. 注入“磁盘文件全部恢复成功后，最终 SQLite 提交失败”的钩子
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
            // 提交前那一刻磁盘已经被恢复成 v1-original 了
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

    // 3. 断言磁盘三类变更全部被进程内 CAS 补偿回“回退前状态”
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"v2-agent-edit");
    assert_eq!(fs::read(ws_root.join("b.txt")).unwrap(), b"agent-created-b");
    assert!(!ws_root.join("c.txt").exists(), "c.txt must be deleted back after compensation");

    // 4. 断言数据库未发生回退
    let post_fail_ctx = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(post_fail_ctx.window_messages.len(), pre_revert_snap.window_messages.len());
    assert!(post_fail_ctx.file_changes.iter().all(|fc| fc.phase == harness_types::events::FileChangePhase::Applied));

    // 5. 若某文件补偿失败，错误消息必须明确包含失败路径与失败原因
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
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    fs::write(ws_root.join("a.txt"), b"v1-original").unwrap();

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();
    handle.submit_turn(TurnRequest::new("Baseline turn")).await.unwrap();
    let cp0 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // a.txt 被改写；d.txt 由 agent 新建后又删除，回退前后磁盘上都不存在。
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

    // 补偿成功后挂起的回退意图已清除，后续文件回退不会被“仍需恢复”拒绝。
    execute_store_revert_with_hook(&store, &req, &cfg, &HarnessFeatures::default(), None)
        .expect("follow-up revert must not be blocked by a stale rewind intent");
    assert_eq!(fs::read(ws_root.join("a.txt")).unwrap(), b"v1-original");
    assert!(!ws_root.join("d.txt").exists());
}

fn assert_tool_calls_paired(messages: &[harness_types::events::Message], label: &str) {
    let results: Vec<&CallId> = messages
        .iter()
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            Block::ToolResult { call_id, .. } => Some(call_id),
            _ => None,
        })
        .collect();
    for block in messages.iter().flat_map(|m| m.blocks.iter()) {
        if let Block::ToolUse { call_id, .. } = block {
            assert!(results.contains(&call_id), "{label}: tool_use {call_id:?} has no tool_result");
        }
    }
}

struct BlockingToolRunner {
    started: Arc<tokio::sync::Notify>,
}

impl ToolRunner for BlockingToolRunner {
    fn execute(
        &self,
        _call_id: CallId,
        _name: String,
        _input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            cancel.cancelled().await;
            ToolExecResult::ok_readonly("partial output before stop")
        })
    }
}

async fn run_unfinished_notification_tool_turn(cancel_while_running: bool) {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-wake-tools".to_string());
    let workspace_id = WorkspaceId("ws-wake-tools".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    store
        .enqueue_job_notification(
            "notif-wake-tools",
            session_id.as_str(),
            "job.bridge",
            &json!({"job_id": "job-wake-tools", "status": "succeeded"}).to_string(),
            1_700_000_000_500,
        )
        .unwrap();

    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::ToolCall {
                    call_id: CallId("c-wake-1".to_string()),
                    name: "grep_search".to_string(),
                    input: json!({"pattern": "a"}),
                },
                ModelEvent::ToolCall {
                    call_id: CallId("c-wake-2".to_string()),
                    name: "grep_search".to_string(),
                    input: json!({"pattern": "b"}),
                },
                ModelEvent::Finished { finish_reason: "tool_calls".to_string(), native_finish_reason: None },
            ],
        }],
    ));
    let started = Arc::new(tokio::sync::Notify::new());
    let tools = Arc::new(BlockingToolRunner { started: Arc::clone(&started) });
    let mut cfg =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id.clone(), ws_root.clone())
            .with_context_config(test_context_config(200_000, ContextLimits::default()));
    if !cancel_while_running {
        cfg.max_steps_per_turn = 1;
    }
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    let mut wake = TurnRequest::new("background job finished");
    wake.job_notification_ids = vec!["notif-wake-tools".to_string()];
    let reply = handle.submit_turn_channel(wake).await.unwrap();
    let expected = if cancel_while_running {
        tokio::time::timeout(std::time::Duration::from_secs(5), started.notified()).await.unwrap();
        assert!(handle.cancel_active_turn().await.unwrap());
        RunStatus::Cancelled
    } else {
        RunStatus::Failed
    };
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), reply).await.unwrap().unwrap().unwrap();
    assert_eq!(outcome.status, expected);

    let window = handle.context_snapshot().await.unwrap().window_messages;
    assert!(window.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::ToolUse { .. }))));
    assert_tool_calls_paired(&window, "live window");
    if cancel_while_running {
        // 已执行的调用保留真实输出，未开始的调用标为取消。
        let result_of = |id: &str| {
            window
                .iter()
                .flat_map(|m| m.blocks.iter())
                .find_map(|b| match b {
                    Block::ToolResult { call_id, content, .. } if call_id.0 == id => Some(content.clone()),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(result_of("c-wake-1"), "partial output before stop");
        assert!(result_of("c-wake-2").starts_with("CANCELLED:"));
    }
    let rebuilt = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_tool_calls_paired(&rebuilt.window_messages, "rebuilt window");

    handle.submit_turn(TurnRequest::new("next question")).await.unwrap();
    let last = backend.requests().pop().unwrap();
    assert_tool_calls_paired(&last.messages, "next request");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancelled_notification_tool_batch_pairs_every_tool_call() {
    run_unfinished_notification_tool_turn(true).await;
}

#[tokio::test]
async fn notification_turn_over_step_limit_pairs_every_tool_call() {
    run_unfinished_notification_tool_turn(false).await;
}

#[test]
fn a_damaged_revert_record_stops_neither_the_start_nor_the_other_records() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let sid = SessionId::new("damaged-rewind");
    let store = init_store_and_session(tmp.path(), &root, &sid, &WorkspaceId::new("work"));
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
        let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
        let cfg = test_context_config(200_000, ContextLimits::default());
        let features = HarnessFeatures::default();
        runtime.block_on(async {
            let handle = SessionActorHandle::spawn(
                SessionActorConfig::new(sid.clone(), features.clone(), test_router_config(&sid))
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

fn context_retention_fixture(
    sid: &str,
    backend: Arc<RecordingBackend>,
    delegation: bool,
) -> (TempDir, Arc<Store>, SessionActorConfig, SessionActorHandle) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new(sid);
    let wid = WorkspaceId::new("retention-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let mut cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    if delegation {
        cfg = cfg.with_in_turn_rollovers(12, None, json!({"mode":"classic_tools","tools":[]}));
    }
    let handle = SessionActorHandle::spawn(
        cfg.clone(),
        backend,
        Arc::new(ScriptedToolRunner::new(vec![ToolExecResult::ok_readonly("TOOL_EVIDENCE")])),
    )
    .unwrap();
    (tmp, store, cfg, handle)
}

async fn skeletal_switch(handle: &SessionActorHandle) -> harness_runtime::SkeletalHandoffResult {
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap()
        .handoff_result
        .unwrap()
}

#[tokio::test]
async fn handoff_keeps_real_user_input_alongside_later_job_notification() {
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "甲".repeat(10_500) },
                ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
            ],
        }],
    ));
    let (_tmp, store, cfg, handle) = context_retention_fixture("notice-retention", backend.clone(), false);
    let instruction = format!("{} NEVER_DEPLOY", "查看现有数据即可。".repeat(16));
    handle.submit_turn(TurnRequest::new(&instruction)).await.unwrap();
    let mut notice = TurnRequest::new("<task-notification>JOB_DONE</task-notification>");
    notice.job_notification_meta = Some(json!({"kind":"job.subagent"}));
    handle.submit_turn(notice).await.unwrap();
    let switched = skeletal_switch(&handle).await;
    assert!(switched.tower.tier3_text.contains(&instruction));
    assert!(switched.tower.tier3_text.contains("NOTICE] <task-notification>JOB_DONE"));
    assert!(!switched.tower.tier3_text.contains("USER] <task-notification>JOB_DONE"));
    handle.shutdown().await.unwrap();

    let rebuilt = reconstruct_session_context_from_events(&store, &SessionId::new("notice-retention")).unwrap();
    assert_eq!(rebuilt.tower_state.sealed_layer3_text.as_deref(), Some(switched.tower.rendered_text.as_str()));
    let handle = SessionActorHandle::spawn(
        cfg.with_reconstructed_context(rebuilt).with_initial_run_seq(3),
        backend.clone(),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    handle.submit_turn(TurnRequest::new("Continue.")).await.unwrap();
    let wire = backend.requests().pop().unwrap();
    assert!(wire
        .system_layers
        .iter()
        .any(|s| s.contains(&instruction) && s.contains("NOTICE] <task-notification>JOB_DONE")));
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

/// 工具结果抽骨后是空的，进不了塔也不会被淘汰；留在历史里只会让每回合的快照都多存一份原文。
/// Raw tool output has no skeleton, so nothing evicts it: every later snapshot stored it again.
#[tokio::test]
async fn handoff_drops_raw_tool_output_from_the_skeletal_history() {
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "LOOKING_AT_IT".into() },
                ModelEvent::ToolCall {
                    call_id: CallId::new("raw-output"),
                    name: "read".into(),
                    input: json!({"path":"a"}),
                },
                ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
            ],
        }],
    ));
    let (_tmp, store, _, handle) = context_retention_fixture("raw-tool-output", backend, false);
    handle.submit_turn(TurnRequest::new("KEEP_THE_REQUEST")).await.unwrap();
    let window = handle.context_snapshot().await.unwrap().window_messages;
    assert!(serde_json::to_string(&window).unwrap().contains("TOOL_EVIDENCE"));
    skeletal_switch(&handle).await;
    let state = handle.context_snapshot().await.unwrap().tower_state;
    let history = serde_json::to_string(&state.recent_skeletal_history).unwrap();
    assert!(history.contains("KEEP_THE_REQUEST") && history.contains("LOOKING_AT_IT"));
    assert!(!history.contains("TOOL_EVIDENCE"), "{history}");
    // 旧版本存下的快照加载时也要瘦身。
    let mut old = state.clone();
    old.recent_skeletal_history = window;
    let loaded = TowerEngine::from_snapshot(ContextAssemblyConfig::default(), old);
    let loaded = serde_json::to_string(&loaded.state().recent_skeletal_history).unwrap();
    assert!(loaded.contains("KEEP_THE_REQUEST") && !loaded.contains("TOOL_EVIDENCE"), "{loaded}");
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn message_pin_projects_once_before_budget_and_cannot_displace_latest_input() {
    for pin_size in [7_550, 20_000] {
        let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
        let (_tmp, store, _, handle) = context_retention_fixture("pin-retention", backend.clone(), false);
        let original = format!("PIN_MARKER {} PIN_ORIGINAL_TAIL", "甲".repeat(pin_size));
        handle.submit_turn(TurnRequest::new(&original)).await.unwrap();
        let first = handle.context_snapshot().await.unwrap().window_messages[0].clone();
        assert!(handle.toggle_pin(PinTargetKind::Message, first.id.as_str(), true).await.unwrap().changed);
        let latest = format!("{} READ_ONLY", "继续复核。".repeat(40));
        handle.submit_turn(TurnRequest::new(&latest)).await.unwrap();

        let switched = skeletal_switch(&handle).await;
        assert_eq!(switched.tower.rendered_text.matches("PIN_MARKER").count(), 1);
        assert!(switched.tower.tier3_text.contains(&latest));
        assert!(switched.tower.total_tokens <= 15_000, "{}", switched.tower.total_tokens);
        assert_eq!(switched.tower.tier1_text.contains("PIN_ORIGINAL_TAIL"), pin_size == 7_550);
        if pin_size > 15_000 {
            assert!(switched.tower.tier1_text.contains(&format!("[原文见 #{}]", first.seq)));
        }

        handle.submit_turn(TurnRequest::new("Continue.")).await.unwrap();
        let wire = backend.requests().pop().unwrap();
        let system = wire.system_layers.join("\n");
        assert!(system.contains(&latest));
        assert_eq!(system.matches("PIN_MARKER").count(), 1);
        handle.shutdown().await.unwrap();
        let rebuilt = reconstruct_session_context_from_events(&store, &SessionId::new("pin-retention")).unwrap();
        assert!(rebuilt.tower_state.pinned_items.iter().any(|pin| pin.id == first.id.0 && pin.content == original));
        assert_eq!(
            rebuilt.tower_state.recent_skeletal_history.iter().find(|m| m.id == first.id).unwrap().blocks,
            first.blocks
        );
        store.shutdown().unwrap();
    }
}

#[tokio::test]
async fn api_delegation_rollover_sends_live_task_brief_once_with_recent_evidence() {
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta {
                    text: "<note kind=\"progress\" task=\"check\" status=\"active\">NEXT_STEP_MARKER</note>".into(),
                },
                ModelEvent::ToolCall {
                    call_id: CallId::new("inspect"),
                    name: "read".into(),
                    input: json!({"path":"fixture.txt"}),
                },
                ModelEvent::ContextSnapshot { input_tokens: 175_000 },
                ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
            ],
        }],
    ));
    let (_tmp, store, cfg, handle) = context_retention_fixture("brief-retention", backend.clone(), true);
    let brief = format!("TASK_BRIEF_MARKER {}", "甲".repeat(1_050));
    handle.submit_turn(TurnRequest::new(&brief)).await.unwrap();

    let requests = backend.requests();
    assert_eq!(requests.len(), 2);
    let wire = &requests[1];
    assert_eq!(wire.system_layers.iter().map(|s| s.matches("TASK_BRIEF_MARKER").count()).sum::<usize>(), 0);
    assert!(wire.system_layers[2].split("[L3.3").next().unwrap().contains("NEXT_STEP_MARKER"));
    assert_eq!(
        wire.messages
            .iter()
            .filter(|m| m.is_pinned
                && m.is_real_user_input()
                && m.blocks.iter().any(|b| { matches!(b, Block::Text { text } if text == &brief) }))
            .count(),
        1
    );
    assert!(wire.messages.iter().flat_map(|m| &m.blocks).any(|b| {
        matches!(b, Block::ToolResult { call_id, content, .. } if call_id.as_str() == "inspect" && content == "TOOL_EVIDENCE")
    }));
    assert!(wire
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .any(|b| { matches!(b, Block::ToolUse { call_id, .. } if call_id.as_str() == "inspect") }));
    handle.shutdown().await.unwrap();
    let rebuilt = reconstruct_session_context_from_events(&store, &SessionId::new("brief-retention")).unwrap();
    assert!(rebuilt
        .window_messages
        .iter()
        .any(|m| { m.is_pinned && m.blocks.iter().any(|b| matches!(b, Block::Text { text } if text == &brief)) }));
    assert!(rebuilt.tower_state.pinned_items.iter().any(|p| p.kind == "message" && p.content == brief));
    let handle = SessionActorHandle::spawn(
        cfg.with_reconstructed_context(rebuilt).with_initial_run_seq(2),
        backend.clone(),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    handle.submit_turn(TurnRequest::new("Continue.")).await.unwrap();
    let wire = serde_json::to_string(&backend.requests().pop().unwrap()).unwrap();
    assert_eq!(wire.matches("TASK_BRIEF_MARKER").count(), 1);
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn api_delegation_rollover_marks_kept_request_as_already_handled() {
    const NOTE: &str = "[Harness 换窗说明]";
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId::new("first"),
                        name: "read".into(),
                        input: json!({"path":"a.txt"}),
                    },
                    ModelEvent::ContextSnapshot { input_tokens: 20_000 },
                    ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
                ],
            },
            ScriptedStep {
                events: vec![
                    ModelEvent::ToolCall {
                        call_id: CallId::new("second"),
                        name: "read".into(),
                        input: json!({"path":"b.txt"}),
                    },
                    ModelEvent::ContextSnapshot { input_tokens: 175_000 },
                    ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
                ],
            },
        ],
    ));
    let (_tmp, store, _cfg, handle) = context_retention_fixture("resume-note", backend.clone(), true);
    handle.submit_turn(TurnRequest::new("REREAD_SKILL_REQUEST")).await.unwrap();

    let requests = backend.requests();
    assert_eq!(requests.len(), 3);
    let has_note = |wire: &PreparedRequest| {
        wire.messages
            .iter()
            .any(|m| m.blocks.iter().any(|b| matches!(b, Block::Text { text } if text.starts_with(NOTE))))
    };
    assert!(!has_note(&requests[1]), "no note before any rollover");
    let wire = &requests[2];
    let has_call = |id: &str| {
        wire.messages
            .iter()
            .flat_map(|m| &m.blocks)
            .any(|b| matches!(b, Block::ToolUse { call_id, .. } if call_id.as_str() == id))
    };
    assert!(!has_call("first"), "earlier step is moved out of the live window");
    assert!(has_call("second"));
    let trigger = wire
        .messages
        .iter()
        .find(|m| m.blocks.iter().any(|b| matches!(b, Block::Text { text } if text == "REREAD_SKILL_REQUEST")))
        .expect("trigger kept");
    assert_eq!(
        trigger.blocks.iter().filter(|b| matches!(b, Block::Text { text } if text.starts_with(NOTE))).count(),
        1
    );
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn native_handoff_preview_does_not_hide_task_brief_from_the_tower() {
    use harness_runtime::{FakeBackend, FakeStepScript};
    use tokio::sync::Notify;

    let backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    backend.push_scripts([FakeStepScript::text("done").with_barriers(started.clone(), release.clone())]);
    let (_tmp, store, cfg, initial) = context_retention_fixture(
        "native-brief-retention",
        Arc::new(RecordingBackend::new(RequestCapabilities::claude_subscription(), vec![])),
        true,
    );
    initial.shutdown().await.unwrap();
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let entered = started.notified();
    let answer = handle.submit_turn_channel(TurnRequest::new("SDK_TASK_BRIEF")).await.unwrap();
    entered.await;
    let proposal = handle.bridge_handoff("native-brief-retention-run-1".into(), None, None).await.unwrap();
    assert_eq!(proposal["tower"].as_str().unwrap().matches("SDK_TASK_BRIEF").count(), 1);
    release.notify_one();
    assert_eq!(answer.await.unwrap().unwrap().status, RunStatus::Succeeded);
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn pin_toggle_updates_skeletal_history_across_two_handoffs_and_post_handoff_pin() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-pin-history".to_string());
    let workspace_id = WorkspaceId("ws-pin-history".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Turn 1: Pin m1 -> 第一次换窗
    handle.submit_turn(TurnRequest::new("Pinned earlier requirement")).await.unwrap();
    let m1_id = handle.context_snapshot().await.unwrap().window_messages[0].id.0.clone();
    let p1 = handle.toggle_pin(PinTargetKind::Message, &m1_id, true).await.unwrap();
    assert!(p1.changed);

    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    let snap_after_h1 = handle.context_snapshot().await.unwrap();
    assert!(snap_after_h1.tower_state.pinned_items.iter().any(|p| p.id == m1_id));
    assert!(snap_after_h1.tower_state.recent_skeletal_history.iter().any(|m| m.id.0 == m1_id && m.is_pinned));

    // 取消 Pin m1（此时 m1 已在 recent_skeletal_history，不在 window_messages）
    let unpin_out = handle.toggle_pin(PinTargetKind::Message, &m1_id, false).await.unwrap();
    assert!(unpin_out.changed);
    let snap_unpinned = handle.context_snapshot().await.unwrap();
    assert!(
        !snap_unpinned.tower_state.pinned_items.iter().any(|p| p.id == m1_id),
        "m1 must be removed from pinned_items"
    );
    assert!(
        snap_unpinned.tower_state.recent_skeletal_history.iter().any(|m| m.id.0 == m1_id && !m.is_pinned),
        "recent_skeletal_history must sync m1.is_pinned = false"
    );

    // Turn 2（不 Pin） -> 第二次换窗：m1 绝不能被重新钉回，m2 进入历史
    handle.submit_turn(TurnRequest::new("Unpinned turn 2 later promoted")).await.unwrap();
    let m2_id = handle.context_snapshot().await.unwrap().window_messages[0].id.0.clone();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    let snap_after_h2 = handle.context_snapshot().await.unwrap();
    assert!(
        !snap_after_h2.tower_state.pinned_items.iter().any(|p| p.id == m1_id),
        "second handoff must NOT re-pin m1 after unpin!"
    );

    // 给已经进入抽骨历史（recent_skeletal_history）的 m2 新加 Pin，必须立即生效且跨换窗/重启持久保留
    let pin_hist = handle.toggle_pin(PinTargetKind::Message, &m2_id, true).await.unwrap();
    assert!(pin_hist.changed, "pinning message already in skeletal history must take effect");
    let snap_m2_pinned = handle.context_snapshot().await.unwrap();
    assert!(snap_m2_pinned.tower_state.pinned_items.iter().any(|p| p.id == m2_id));
    assert!(snap_m2_pinned.tower_state.recent_skeletal_history.iter().any(|m| m.id.0 == m2_id && m.is_pinned));

    // Turn 3 -> 第三次换窗 + 重启重放：m1 仍未 Pin，m2 依然永驻
    handle.submit_turn(TurnRequest::new("Turn 3")).await.unwrap();
    handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    let online_final = handle.context_snapshot().await.unwrap();
    handle.shutdown().await.unwrap();

    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert!(!reconstructed.tower_state.pinned_items.iter().any(|p| p.id == m1_id));
    assert!(reconstructed.tower_state.pinned_items.iter().any(|p| p.id == m2_id));
    assert_eq!(reconstructed.tower_state.pinned_items, online_final.tower_state.pinned_items);
}

#[tokio::test]
async fn upsert_hot_file_preserves_pin_and_matches_replay_on_immediate_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-hotfile-pin-parity".to_string());
    let workspace_id = WorkspaceId("ws-hotfile-pin-parity".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(
        cfg,
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();

    // 1. 写入已 Pin 的热文件
    handle
        .upsert_hot_file(HotFileEntry {
            path_display: "src/lib.rs".to_string(),
            rev_short: "rev1".to_string(),
            last_touched_seq: 1,
            is_pinned: true,
        })
        .await
        .unwrap();

    // 2. 更新同一热文件时传 is_pinned = false，在线与 Store 都必须保留原 Pin
    handle
        .upsert_hot_file(HotFileEntry {
            path_display: "src/lib.rs".to_string(),
            rev_short: "rev2".to_string(),
            last_touched_seq: 5,
            is_pinned: false,
        })
        .await
        .unwrap();

    let online_snap = handle.context_snapshot().await.unwrap();
    assert_eq!(online_snap.tower_state.hot_files.len(), 1);
    assert_eq!(online_snap.tower_state.hot_files[0].rev_short, "rev2");
    assert!(online_snap.tower_state.hot_files[0].is_pinned);

    // 3. 立即关闭并重启重建，事件重放与重建后的在线状态必须与重启前完全一致
    handle.shutdown().await.unwrap();
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.tower_state.hot_files, online_snap.tower_state.hot_files);

    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()))
        .with_reconstructed_context(reconstructed);
    let handle2 = SessionActorHandle::spawn(
        cfg2,
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let restarted_snap = handle2.context_snapshot().await.unwrap();
    assert_eq!(restarted_snap.tower_state, online_snap.tower_state);
    handle2.shutdown().await.unwrap();
}

#[tokio::test]
async fn manual_compact_after_both_revert_and_readonly_probe_rejects_squash() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    fs::write(ws_root.join("target.rs"), b"fn orig() {}").unwrap();
    let session_id = SessionId("sess-both-revert-ro-compact".to_string());
    let workspace_id = WorkspaceId("ws-both-revert-ro-compact".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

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
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
    let mem_cfg = SessionActorConfig::new(mem_sid.clone(), HarnessFeatures::default(), test_router_config(&mem_sid))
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
async fn prepared_input_estimate_counts_fork_prefix_and_extra_layers_but_real_usage_wins() {
    for actual in [None, Some(1_200)] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let sid = SessionId::new("fork-envelope");
        let wid = WorkspaceId::new("ws-envelope");
        let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
        let tools = json!({"mode":"classic_tools","tools":[{"name":"read","description":"Read a file."}]});
        let inherited = vec!["甲".repeat(9_000), "project".into(), "prior context".into()];
        let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
            .with_store(store.clone())
            .with_workspace(wid, root)
            .with_context_config(test_context_config(200_000, ContextLimits::default()))
            .with_in_turn_rollovers(12, Some((inherited.clone(), tools.clone())), tools.clone());
        let mut events = vec![ModelEvent::TextDelta { text: "done".into() }];
        if let Some(input_tokens) = actual {
            events.push(ModelEvent::ContextSnapshot { input_tokens });
        }
        events.push(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None });
        let backend =
            Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![ScriptedStep { events }]));
        let handle =
            SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
        let mut turn = TurnRequest::new("check");
        turn.system_layers.push("乙".repeat(1_500));
        handle.submit_turn(turn).await.unwrap();
        let wire = backend.requests().pop().unwrap();
        assert_eq!(&wire.system_layers[..3], inherited.as_slice());
        let expected = wire.system_layers.iter().map(|s| estimate_tokens(s)).sum::<u64>()
            + wire.messages.iter().map(harness_context::estimate_message_tokens).sum::<u64>()
            + harness_context::sandwich::estimate_tool_schema_tokens(&wire.tools_schema);
        let context = handle.context_snapshot().await.unwrap();
        assert_eq!(context.effective_window_tokens, actual.unwrap_or(expected));
        assert_eq!(
            context.window_usage_source,
            if actual.is_some() { WindowUsageSource::ReportedCanonical } else { WindowUsageSource::LocalEstimated }
        );
        handle.shutdown().await.unwrap();
        store.shutdown().unwrap();
    }
}

#[tokio::test]
async fn cold_context_estimate_counts_restored_image_blocks_not_storage_refs() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("image-envelope");
    let wid = WorkspaceId::new("ws-image-envelope");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let handle =
        SessionActorHandle::spawn(cfg.clone(), backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let blob = store.put_blob(&vec![1; 150 * 1024], "image/png").unwrap();
    let mut turn = TurnRequest::new("check images");
    turn.user_content = std::iter::once(Block::Text { text: "check images".into() })
        .chain((0..20).map(|i| Block::Image { blob: blob.clone(), alt_text: Some(format!("fixture {i}")) }))
        .collect();
    handle.submit_turn(turn).await.unwrap();
    handle.shutdown().await.unwrap();
    let state = reconstruct_session_context_from_events(&store, &sid).unwrap();
    assert!(state.last_canonical_input_usage.is_none());
    let expected = state.window_messages.iter().map(harness_context::estimate_message_tokens).sum::<u64>()
        + state.tower_state.sealed_layer3_text.as_deref().map_or(0, estimate_tokens);
    assert!(expected >= 23_000, "{expected}");
    let handle = SessionActorHandle::spawn(
        cfg.with_reconstructed_context(state).with_initial_run_seq(2),
        backend,
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let context = handle.context_snapshot().await.unwrap();
    assert_eq!(context.effective_window_tokens, expected);
    assert_eq!(context.window_usage_source, WindowUsageSource::LocalEstimated);
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn canonical_input_usage_persists_across_restart_and_triggers_cache_ttl_handoff() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-restart-ttl-usage".to_string());
    let workspace_id = WorkspaceId("ws-restart-ttl-usage".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    let clock = Arc::new(ManualClock::new(1_000_000));

    // 1. Turn 1 报告规范输入用量 30_000（~30.6% > 25% cache_expiry_handoff_ratio）
    let backend1 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "Turn 1 cached response".to_string() },
                ModelEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: 10_000,
                        output_tokens: 9_000, // 输出绝不计入换窗输入用量
                        cache_read_tokens: 15_000,
                        cache_write_tokens: 5_000,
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
        }],
    ));
    let cfg1 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true))
        .with_clock(Arc::clone(&clock) as Arc<dyn harness_runtime::Clock>);
    let h1 = SessionActorHandle::spawn(cfg1, backend1, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    let t1 = h1.submit_turn(TurnRequest::new("Turn 1")).await.unwrap();
    assert_eq!(t1.epoch_no, 1);
    let snap1 = h1.context_snapshot().await.unwrap();
    assert_eq!(snap1.window_usage_source, WindowUsageSource::ReportedCanonical);
    assert_eq!(snap1.effective_window_tokens, 30_000);
    h1.shutdown().await.unwrap();

    // 2. 重启重建（不传 estimated_window_tokens，验证从事件恢复规范用量 30_000）
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(reconstructed.last_canonical_input_usage.map(|u| u.total_input_tokens), Some(30_000));

    let backend2 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "Turn 2 post-restart ttl handoff".to_string() },
                ModelEvent::Finished { finish_reason: "stop".to_string(), native_finish_reason: None },
            ],
        }],
    ));
    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true))
        .with_reconstructed_context(reconstructed)
        .with_clock(Arc::clone(&clock) as Arc<dyn harness_runtime::Clock>);
    let h2 = SessionActorHandle::spawn(cfg2, backend2.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let snap_restarted = h2.context_snapshot().await.unwrap();
    assert_eq!(snap_restarted.window_usage_source, WindowUsageSource::ReportedCanonical);
    assert_eq!(snap_restarted.effective_window_tokens, 30_000);

    // 3. 超过 300s TTL，Turn 2 首次请求组装前必须触发 CacheExpired 抽骨换窗
    clock.advance_ms(301_000);
    let t2 = h2.submit_turn(TurnRequest::new("Turn 2 after restart and TTL")).await.unwrap();
    assert_eq!(t2.epoch_no, 2);
    assert_eq!(
        t2.handoff_decision.as_ref().map(|d| d.action),
        Some(HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired })
    );
    let snap2 = h2.context_snapshot().await.unwrap();
    let layer3 = snap2.tower_state.sealed_layer3_text.as_deref().expect("Turn 2 epoch must have sealed Layer 3");
    let reqs = backend2.requests();
    assert!(reqs[0].system_layers.iter().any(|l| l.contains(layer3)));
    // Turn 2 本身无 Usage 回报，因此明确回退标为 LocalEstimated
    assert_eq!(snap2.window_usage_source, WindowUsageSource::LocalEstimated);

    h2.shutdown().await.unwrap();
}
#[tokio::test]
async fn hot_file_pin_after_context_revert_matches_replay_on_immediate_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-hotfile-revert-pin-parity".to_string());
    let workspace_id = WorkspaceId("ws-hotfile-revert-pin-parity".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(
        cfg,
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();

    // 1. 先登记一个未 Pin 的热文件
    handle
        .upsert_hot_file(HotFileEntry {
            path_display: "src/pinned.rs".to_string(),
            rev_short: "rev1".to_string(),
            last_touched_seq: 1,
            is_pinned: false,
        })
        .await
        .unwrap();

    // 2. 建 checkpoint（快照里该热文件仍未 Pin）
    handle.submit_turn(TurnRequest::new("Checkpoint before pin")).await.unwrap();
    let cp1 = handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap();

    // 3. Pin 该热文件（此时库内 file_workset.is_pinned = 1）
    let pin = handle.toggle_pin(PinTargetKind::FileSlice, "src/pinned.rs".to_string(), true).await.unwrap();
    assert!(pin.changed);
    assert!(handle.context_snapshot().await.unwrap().tower_state.hot_files[0].is_pinned);

    // 4. 再走一个回合，然后 ContextOnly 回退到该 checkpoint：在线 Pin 必须消失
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

    // 5. 回退后以 is_pinned = false 更新同一热文件
    handle
        .upsert_hot_file(HotFileEntry {
            path_display: "src/pinned.rs".to_string(),
            rev_short: "rev2".to_string(),
            last_touched_seq: 5,
            is_pinned: false,
        })
        .await
        .unwrap();

    let online = handle.context_snapshot().await.unwrap();
    assert_eq!(online.tower_state.hot_files.len(), 1);
    assert_eq!(online.tower_state.hot_files[0].rev_short, "rev2");
    assert!(
        !online.tower_state.hot_files[0].is_pinned,
        "Store must not resurrect the stale DB pin over the online state"
    );

    // 6. 立即重启重放：热文件 Pin 状态必须与在线完全一致
    handle.shutdown().await.unwrap();
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert_eq!(
        reconstructed.tower_state.hot_files, online.tower_state.hot_files,
        "event replay must adopt the hot_file_upsert payload verbatim"
    );

    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

fn usage_step(text: &str) -> ScriptedStep {
    ScriptedStep {
        events: vec![
            ModelEvent::TextDelta { text: text.to_string() },
            ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 10_000,
                    output_tokens: 9_000,
                    cache_read_tokens: 15_000,
                    cache_write_tokens: 5_000,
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
    }
}

#[tokio::test]
async fn manual_squash_clears_canonical_usage_and_matches_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-squash-usage-parity".to_string());
    let workspace_id = WorkspaceId("ws-squash-usage-parity".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    // 两个回合都回报规范输入用量 30_000（10k 未命中 + 15k cache_read + 5k cache_write），约 30%。
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![usage_step("Turn 1 cached response"), usage_step("Turn 2 cached response")],
    ));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

    let cfg2 = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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

#[tokio::test]
async fn tool_exec_result_hot_files_persist_to_workset_preserve_pin_and_replay_on_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-tool-hotfile".to_string());
    let workspace_id = WorkspaceId("ws-tool-hotfile".to_string());
    let store = init_store_and_session(tmp.path(), &ws_root, &session_id, &workspace_id);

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
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), test_router_config(&session_id))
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
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let config = || test_context_config(200_000, ContextLimits::default());
    let actor = SessionActorHandle::spawn(
        SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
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

#[tokio::test]
async fn hot_actor_refuses_fence_after_failed_meter_write_without_interrupting_turn() {
    use harness_runtime::{FakeBackend, FakeStepScript, FakeToolRunner};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("meter-fence-fixture");
    let wid = WorkspaceId::new("meter-fence-workspace");
    let store = init_store_and_session(temp.path(), &root, &sid, &wid);
    store
        .write_with(|tx, _| {
            tx.execute_batch(
                "CREATE TEMP TRIGGER fail_meter BEFORE INSERT ON event WHEN new.type='usage.recorded'
                          BEGIN SELECT RAISE(ABORT,'synthetic usage persistence failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::claude_subscription()));
    backend.push_script(FakeStepScript::from_events(vec![
        Ok(ModelEvent::PartialUsage { usage: TokenUsage { input_tokens: 3, ..Default::default() } }),
        Ok(ModelEvent::NativeItemCaptured {
            item: harness_types::NativeItem {
                backend: "claude-bridge".into(),
                kind: "keeper_fence".into(),
                payload: json!({"deploy_id":1}),
            },
        }),
        Ok(ModelEvent::TextDelta { text: "old brain still serves".into() }),
        Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
    ]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root);
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();
    let outcome =
        tokio::time::timeout(std::time::Duration::from_secs(5), actor.submit_turn(TurnRequest::new("fixture")))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(outcome.assistant_text, "old brain still serves");
    assert!(actor.hot_snapshot(1).await.unwrap().is_none());
    actor.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

fn safeguards_error() -> harness_runtime::FakeStepScript {
    harness_runtime::FakeStepScript::error(ProviderError::Transport {
        message: "API Error: Opus 5.5's safeguards flagged this message (https://www.anthropic.com/legal/aup).".into(),
        retryable: false,
    })
}

/// Plays the Claude bridge: when the retried step starts, preview and commit the window switch.
async fn simulate_bridge_switch(handle: &SessionActorHandle, run: &str, old: &str, new: &str) {
    use harness_runtime::rewind::NativeHandoffCommit;
    let preview = handle.bridge_handoff(run.into(), None, None).await.unwrap();
    let epoch = preview["epoch_id"].as_str().unwrap().to_owned();
    handle
        .bridge_handoff(
            run.into(),
            Some(epoch),
            Some(NativeHandoffCommit {
                backend_kind: "claude-bridge".into(),
                run_id: run.into(),
                old_ref: old.into(),
                new_ref: new.into(),
                token: format!("tok-{new}"),
                input_tokens: 10_000,
                forced: true,
                system_prompt: None,
                first_sdk_request: None,
            }),
        )
        .await
        .unwrap();
}

async fn safety_handoff_fixture(
    sid: &str,
    scripts: Vec<harness_runtime::FakeStepScript>,
) -> (TempDir, Arc<harness_runtime::FakeBackend>, Arc<harness_runtime::FakeToolRunner>, SessionActorHandle) {
    use harness_runtime::FakeBackend;
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new(sid);
    let wid = WorkspaceId::new("ws-safety");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let backend = Arc::new(FakeBackend::new(caps));
    backend.push_scripts(scripts);
    let mut cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store)
        .with_workspace(wid, root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    cfg.auto_retry_safety_block = true;
    let tools = Arc::new(harness_runtime::FakeToolRunner::new());
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools.clone()).unwrap();
    (tmp, backend, tools, handle)
}

fn warning_codes_of(events: &[harness_types::events::PersistentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            harness_types::events::PersistentEvent::ProviderWarning { code, .. } => Some(code.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn bridge_safety_block_switches_to_a_new_window_then_retry_succeeds() {
    use harness_runtime::FakeStepScript;
    use tokio::sync::Notify;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (_tmp, backend, tools, handle) = safety_handoff_fixture(
        "safety-switch",
        vec![
            FakeStepScript::tool_calls(vec![(CallId::new("first"), "read".into(), serde_json::json!({"path":"x"}))]),
            safeguards_error(),
            FakeStepScript::text("continued").with_barriers(started.clone(), release.clone()),
        ],
    )
    .await;
    tools.push_results([ToolExecResult::ok_readonly("first result")]);
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    assert_eq!(tools.executed_calls().len(), 1);
    assert_eq!(backend.safety_window_arms(), 1, "the retry must be preceded by a window switch request");
    simulate_bridge_switch(&handle, "safety-switch-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Succeeded);
    assert_eq!(out.assistant_text, "continued");
    assert_eq!(warning_codes_of(&out.events), vec!["SAFETY_BLOCK_RETRY"]);
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, harness_types::events::PersistentEvent::ProviderWarning { message, .. }
        if message.contains("已切换新窗口后重试（第 1 次）"))));
    assert_eq!(backend.recorded_requests().len(), 3);
    assert_eq!(tools.executed_calls().len(), 1);
    assert_eq!(out.tool_outputs[0].output, "first result");
}

#[tokio::test]
async fn failed_step_after_a_handoff_does_not_report_the_old_window_size() {
    use harness_runtime::FakeStepScript;
    use tokio::sync::Notify;
    const OLD_WINDOW_TOKENS: u64 = 150_000;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut measured = FakeStepScript::tool_calls(vec![(CallId::new("first"), "read".into(), json!({"path":"x"}))]);
    measured.events.insert(0, Ok(ModelEvent::ContextSnapshot { input_tokens: OLD_WINDOW_TOKENS }));
    let mut failing =
        FakeStepScript::error(ProviderError::Transport { message: "connection reset".into(), retryable: false });
    // The bridge commits its new window while the second step is in flight.
    failing.on_start = Some(started.clone());
    failing.wait_for_release = Some(release.clone());
    let (_tmp, _backend, tools, handle) = safety_handoff_fixture("stale-size", vec![measured, failing]).await;
    tools.push_results([ToolExecResult::ok_readonly("first result")]);
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    simulate_bridge_switch(&handle, "stale-size-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Failed);
    let after = handle.context_snapshot().await.unwrap();
    assert!(
        after.effective_window_tokens < OLD_WINDOW_TOKENS,
        "the new window was reported with the old window's {} tokens",
        after.effective_window_tokens
    );
}

#[tokio::test]
async fn bridge_safety_block_in_the_new_window_stops_without_switching_again() {
    assert_safety_retry_stops_in_new_window(safeguards_error()).await;
    let mut refusal = harness_runtime::FakeStepScript::text("");
    refusal.events = vec![Ok(ModelEvent::Finished { finish_reason: "refusal".into(), native_finish_reason: None })];
    assert_safety_retry_stops_in_new_window(refusal).await;
}

async fn assert_safety_retry_stops_in_new_window(mut blocked: harness_runtime::FakeStepScript) {
    use harness_runtime::FakeStepScript;
    use tokio::sync::Notify;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    // Wait for the simulated bridge to commit before delivering the second block.
    blocked.on_start = Some(started.clone());
    blocked.wait_for_release = Some(release.clone());
    let (_tmp, backend, _tools, handle) =
        safety_handoff_fixture("safety-twice", vec![safeguards_error(), blocked, FakeStepScript::text("must not run")])
            .await;
    let listener = started.notified();
    let turn = handle.submit_turn_channel(TurnRequest::new("do it")).await.unwrap();
    listener.await;
    simulate_bridge_switch(&handle, "safety-twice-run-1", "old-native", "new-native").await;
    release.notify_one();
    let out = turn.await.unwrap().unwrap();
    assert_eq!(out.status, RunStatus::Failed);
    assert_eq!(backend.safety_window_arms(), 1, "only one window switch per user message");
    assert_eq!(backend.recorded_requests().len(), 2);
    assert_eq!(warning_codes_of(&out.events), vec!["SAFETY_BLOCK_RETRY", "SAFETY_BLOCK_RETRY_EXHAUSTED"]);
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, harness_types::events::PersistentEvent::ProviderWarning { message, .. }
        if message.contains("新窗口仍被拦截，已停止"))));
}

/// Official ChatGPT subscription host: same in-turn window switch as the other native API kinds.
struct ChatgptKindBackend(RecordingBackend);
impl RuntimeBackend for ChatgptKindBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }
    fn tier_cache_provider_kind(&self, _: &ProviderId) -> String {
        "chatgpt".into()
    }
    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }
}

#[tokio::test]
async fn chatgpt_kind_switches_window_inside_the_turn_at_the_force_line() {
    let inner = RecordingBackend::new(
        RequestCapabilities::native_api(100_000),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta {
                    text: "<note kind=\"progress\" task=\"check\" status=\"active\">CHATGPT_NEXT</note>".into(),
                },
                ModelEvent::ToolCall {
                    call_id: CallId::new("inspect"),
                    name: "read".into(),
                    input: json!({"path":"fixture.txt"}),
                },
                ModelEvent::ContextSnapshot { input_tokens: 99_000 },
                ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
            ],
        }],
    );
    let backend = Arc::new(ChatgptKindBackend(inner));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("chatgpt-midturn");
    let wid = WorkspaceId::new("chatgpt-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root)
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true));
    let handle = SessionActorHandle::spawn(
        cfg,
        backend.clone(),
        Arc::new(ScriptedToolRunner::new(vec![ToolExecResult::ok_readonly("TOOL_EVIDENCE")])),
    )
    .unwrap();
    let out = handle.submit_turn(TurnRequest::new("long chatgpt task")).await.unwrap();
    assert_eq!(out.status, RunStatus::Succeeded);
    let requests = backend.0.requests();
    assert_eq!(requests.len(), 2, "the turn continues with a second step");
    let wire = serde_json::to_string(&requests[1]).unwrap();
    assert!(wire.contains("CHATGPT_NEXT"), "new window carries the note");
    assert!(wire.contains("TOOL_EVIDENCE"));
    let snap = handle.context_snapshot().await.unwrap();
    assert_eq!(snap.tower_state.epoch_no, 2, "window switched inside the turn");
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

/// Mid-turn window switch is gated by input_boundary (capability), not by provider kind.
struct BoundaryKindBackend(RecordingBackend, &'static str, harness_runtime::InputBoundary);
impl RuntimeBackend for BoundaryKindBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }
    fn tier_cache_provider_kind(&self, _: &ProviderId) -> String {
        self.1.into()
    }
    fn input_boundary(
        &self,
        _: &SessionId,
        _: &ProviderId,
        _: &harness_types::RunId,
    ) -> harness_runtime::InputBoundary {
        self.2
    }
    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }
}

async fn midturn_epoch_for(kind: &'static str, boundary: harness_runtime::InputBoundary) -> u64 {
    let steps = vec![
        ScriptedStep {
            events: vec![
                ModelEvent::TextDelta {
                    text: "<note kind=\"progress\" task=\"check\" status=\"active\">GATE_NEXT</note>".into(),
                },
                ModelEvent::ToolCall {
                    call_id: CallId::new("inspect"),
                    name: "read".into(),
                    input: json!({"path":"fixture.txt"}),
                },
                ModelEvent::ContextSnapshot { input_tokens: 99_000 },
                ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None },
            ],
        },
        ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "done".into() },
                ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
            ],
        },
    ];
    let inner = RecordingBackend::new(RequestCapabilities::native_api(100_000), steps);
    let backend = Arc::new(BoundaryKindBackend(inner, kind, boundary));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("gate-midturn");
    let wid = WorkspaceId::new("gate-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store.clone())
        .with_workspace(wid, root)
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true));
    let handle = SessionActorHandle::spawn(
        cfg,
        backend.clone(),
        Arc::new(ScriptedToolRunner::new(vec![ToolExecResult::ok_readonly("TOOL_EVIDENCE")])),
    )
    .unwrap();
    let _ = handle.submit_turn(TurnRequest::new("gate task")).await.unwrap();
    let epoch = handle.context_snapshot().await.unwrap().tower_state.epoch_no;
    handle.shutdown().await.unwrap();
    store.shutdown().unwrap();
    epoch as u64
}

#[tokio::test]
async fn midturn_window_switch_follows_input_boundary_not_kind() {
    assert_eq!(midturn_epoch_for("agy", harness_runtime::InputBoundary::Api).await, 2, "agy gateway (Api) switches");
    assert_eq!(
        midturn_epoch_for("agy", harness_runtime::InputBoundary::NextTurn).await,
        1,
        "agy native (NextTurn) does not"
    );
}

// 回合首步强制换窗必须把触发原因写进 context.activated / Forced turn-start handoff records its trigger.
#[tokio::test]
async fn forced_turn_start_handoff_records_trigger_on_context_activated() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("trigger-rec");
    let wid = WorkspaceId::new("trigger-rec-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
        .with_store(store.clone())
        .with_workspace(wid.clone(), root.clone())
        .with_context_config(test_context_config(200_000, ContextLimits::default()).with_auto_handoff_on_force(true))
        .with_estimated_window_tokens(199_000);
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    handle.submit_turn(TurnRequest::new("go")).await.unwrap();
    handle.shutdown().await.unwrap();
    let sidc = sid.clone();
    let payload: String = store.read_with(move |c| Ok(c.query_row(
        "SELECT payload_json FROM event WHERE stream_id=?1 AND type='context.activated' AND json_extract(payload_json,'$.reason')='skeletal_handoff' ORDER BY rowid DESC LIMIT 1",
        [sidc.as_str()], |r| r.get::<_, String>(0))?)).unwrap();
    let v: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(v["trigger"]["handoff_reason"], "force_threshold", "{payload}");
    assert_eq!(v["trigger"]["usage_tokens"], 199_000, "{payload}");
    assert_eq!(v["trigger"]["usage_source"], "local_estimated", "{payload}");
    assert!(v["trigger"]["effective_limit"].as_u64().unwrap() > 0, "{payload}");
}

/// The provider declares no lossless switch, so the route kind has to tell that the prefix survives.
#[tokio::test]
async fn effort_change_on_a_subscription_route_runs_on_the_main_line() {
    use harness_runtime::RoutingMode;
    use harness_types::{ModelSelector, OverrideDuration, ThinkingLevel};
    for (kind, expected) in [("chatgpt", RoutingMode::InPlace), ("responses", RoutingMode::ShadowConsultAndInject)] {
        let backend = Arc::new(BoundaryKindBackend(
            RecordingBackend::new(RequestCapabilities::native_api(100_000), vec![]),
            kind,
            harness_runtime::InputBoundary::Api,
        ));
        let sid = SessionId::new("subscription-effort");
        let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), test_router_config(&sid))
            .with_estimated_window_tokens(12_000);
        let handle =
            SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
        let out = handle
            .submit_turn(TurnRequest::new("go").with_override(ModelSelector {
                tier: None,
                explicit_model: None,
                thinking: Some(ThinkingLevel::Low),
                duration: OverrideDuration::Turn,
            }))
            .await
            .unwrap();
        assert_eq!(out.override_outcomes[0].routing_mode, expected, "{kind}");
        if expected == RoutingMode::InPlace {
            let requests = backend.0.requests();
            assert_eq!(requests.len(), 1, "no side request");
            assert_eq!(requests[0].thinking, ThinkingLevel::Low);
        }
        handle.shutdown().await.unwrap();
    }
}
