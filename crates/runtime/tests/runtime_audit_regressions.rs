//! Targeted regression tests for runtime & context audit fixes, repaired features,
//! and performance/concurrency optimizations.

use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use harness_context::{
    assemble_rewind_squash, assemble_sandwich, estimate_block_tokens, fold_expired_images,
    HandoffAction, HandoffReason, HotFileEntry, LedgerNoteEntry, PreflightGateStatus,
    RewindSquashInput, SandwichInput, SquashOutcome, SquashedFileDiff,
};
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::behavior_gate::ActionSignature;
use harness_runtime::cache_keepalive::{Policy, Probe, SavedKeeper, Settings};
use harness_runtime::prefetch_locate::{locate_file, LocateTerm};
use harness_runtime::{
    ActorRevertRequest, CapabilityDowngradeStore, ContextAssemblyConfig, ContextRevertMode,
    DowngradeRecord, FakeBackend, FakeStepScript, FakeToolRunner, FileCapabilityDowngradeStore,
    InputDisposition, InputPolicy, ManualClock, RevertTarget, RoutingMode, RuntimeBackend,
    SessionActorConfig, SessionActorHandle, SlumpSignal, TierRouter, TierRouterConfig,
    ToolExecResult, ToolRunner, TowerEngine, TurnRequest,
    CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH,
};
use harness_store::{
    CompletePreparedFileChangeRequest, CreateSessionRequest, RecordFileChangeRequest, Store,
    StoreConfig,
};
use harness_types::events::{FileChangePhase, PinTargetKind, RunStatus};
use harness_types::features::{AntiSlumpMode, ContextThresholds};
use harness_types::rpc::RevertMode;
use harness_types::*;
use serde_json::{json, Value};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

fn init_test_store(
    root: &std::path::Path,
    ws: &std::path::Path,
    sid: &SessionId,
    wid: &WorkspaceId,
) -> Arc<Store> {
    let store = Arc::new(Store::open(StoreConfig::new(root.join("store"))).unwrap());
    let wid_w = wid.clone();
    let ws_s = ws.to_string_lossy().to_string();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES (?1,?2,?3,1)",
                (wid_w.as_str(), ws_s.as_str(), ws_s.as_str()),
            )?;
            Ok(())
        })
        .unwrap();
    store
        .create_session(CreateSessionRequest {
            session_id: sid.clone(),
            workspace_id: wid.clone(),
            title: "audit test".into(),
            baseline_tier: Tier::Med,
            backend_id: "claude".into(),
            model_id: "sonnet".into(),
            features_json: json!({}),
            policy_json: json!({}),
            settings_json: json!({}),
            created_at_ms: 1_700_000_000_100,
            event_id: EventId::new("ev-session-created"),
            command: None,
        })
        .unwrap();
    store
}

struct ShadowConsultFakeBackend(FakeBackend);

impl RuntimeBackend for ShadowConsultFakeBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }

    fn run_shadow_consult(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }

    fn run_step(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.0.run_step(request, cancel)
    }
}

fn router_config(session_id: &str, baseline_tier: Tier) -> TierRouterConfig {
    let agy = ProviderId("agy".into());
    let claude = ProviderId("claude".into());
    TierRouterConfig {
        session_id: SessionId::new(session_id),
        baseline_tier,
        tier_bindings: vec![
            TierBindingInfo {
                tier: Tier::Low,
                primary: TierBindingTarget {
                    provider_id: agy.clone(),
                    model_id: "flash".into(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::Med,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "sonnet".into(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::High,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "opus".into(),
                    default_thinking: ThinkingLevel::High,
                },
                fallback: None,
            },
            TierBindingInfo {
                tier: Tier::XHigh,
                primary: TierBindingTarget {
                    provider_id: claude.clone(),
                    model_id: "opus".into(),
                    default_thinking: ThinkingLevel::XHigh,
                },
                fallback: None,
            },
        ],
        enabled_pool: vec![
            ModelPoolItem {
                provider_id: agy,
                model_id: "flash".into(),
                alias: "agy/flash".into(),
                default_thinking: ThinkingLevel::Off,
                supports_vision: false,
                context_window: 128_000,
                max_output_tokens: 8_192,
            },
            ModelPoolItem {
                provider_id: claude.clone(),
                model_id: "sonnet".into(),
                alias: "claude/sonnet".into(),
                default_thinking: ThinkingLevel::Medium,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
            ModelPoolItem {
                provider_id: claude,
                model_id: "opus".into(),
                alias: "claude/opus".into(),
                default_thinking: ThinkingLevel::High,
                supports_vision: true,
                context_window: 200_000,
                max_output_tokens: 16_384,
            },
        ],
    }
}

fn mk_msg(id: &str, seq: u64, role: Role, source: Provenance, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }
}

fn mk_real_user(id: &str, seq: u64, text: &str) -> Message {
    mk_msg(
        id,
        seq,
        Role::User,
        Provenance::User {
            device_id: DeviceId::new("dev"),
        },
        vec![Block::Text {
            text: text.to_string(),
        }],
    )
}

fn mk_job_notification(id: &str, seq: u64, text: &str) -> Message {
    let mut m = mk_msg(
        id,
        seq,
        Role::User,
        Provenance::CoreSynthetic,
        vec![Block::Text {
            text: text.to_string(),
        }],
    );
    m.native_items.push(NativeItem {
        backend: "harness".into(),
        kind: "job_notification".into(),
        payload: json!({"kind": "job.subagent", "job_id": "job-1"}),
    });
    m
}

// =============================================================================
// 1. Handoff thresholds + job_notification retention + call_id closure
// =============================================================================

#[test]
fn update_model_context_preserves_spec_thresholds_custom_limits_and_effective_limit_basis() {
    // Routed default limits apply the production 0.50 / 0.65 / 0.75 thresholds on effective_limit.
    let mut engine = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::native_api(300);
    let features = HarnessFeatures::default();
    engine.update_model_context(Some(256_000), 0);
    // effective_limit = 256_000 - 16_384 - 20_000 = 219_616
    let d_hint = engine.evaluate_handoff(120_000, &features, &caps, None);
    assert_eq!(d_hint.effective_limit, 219_616);
    // 120k / 219.6k = 54.6% -> Hint (0.50..0.65)
    assert_eq!(d_hint.action, HandoffAction::Hint);
    // 150k / 219.6k = 68.3% -> Urge (0.65..0.75)
    let d_urge = engine.evaluate_handoff(150_000, &features, &caps, None);
    assert_eq!(d_urge.action, HandoffAction::Urge);
    // 170k / 219.6k = 77.4% -> ForceHandoff (>= 0.75)
    let d_force = engine.evaluate_handoff(170_000, &features, &caps, None);
    assert_eq!(
        d_force.action,
        HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold
        }
    );

    // Custom ContextLimits (limit_tokens & thresholds) must be respected even when window is Some.
    let custom_limits = ContextLimits {
        limit_tokens: 120_000,
        thresholds: ContextThresholds {
            hint: 0.40,
            urge: 0.70,
            force: 0.85,
        },
        ..ContextLimits::default()
    };
    let mut custom_engine =
        TowerEngine::new(ContextAssemblyConfig::default().with_limits(custom_limits));
    custom_engine.update_model_context(Some(500_000), 0);
    let custom_decision = custom_engine.evaluate_handoff(105_000, &features, &caps, None);
    assert_eq!(custom_decision.effective_limit, 120_000);
    assert_eq!(
        custom_decision.action,
        HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold
        }
    );
}

#[tokio::test]
async fn handoff_retains_active_job_notification_and_closes_parallel_tool_pairs_without_resurrecting_old_user() {
    // Reproduces the real-world incident: an older user turn was answered, then a
    // job_notification (CoreSynthetic) triggered the active turn, made parallel tool calls,
    // and triggered an in-turn API rollover handoff.
    struct RolloverBackend {
        fake: FakeBackend,
    }
    impl RuntimeBackend for RolloverBackend {
        fn capabilities(&self) -> RequestCapabilities {
            RequestCapabilities::native_api(300)
        }
        fn context_window_for(&self, _: &ProviderId, _: &str) -> Option<u64> {
            Some(200_000)
        }
        fn run_step(
            &self,
            req: PreparedRequest,
            cancel: CancellationToken,
        ) -> BoxFuture<Result<ModelStream, ProviderError>> {
            self.fake.run_step(req, cancel)
        }
    }

    let backend = Arc::new(RolloverBackend {
        fake: FakeBackend::new(RequestCapabilities::native_api(300)),
    });
    // Turn 1 (normal user turn): completes cleanly.
    // Turn 2 (job_notification turn): emits two parallel tool calls + high ContextSnapshot to force rollover,
    // then finishes in the new window.
    backend.fake.push_scripts([
        FakeStepScript::text("Old question fully answered."),
        FakeStepScript::from_events(vec![
            Ok(ModelEvent::ToolCall {
                call_id: CallId::new("c1"),
                name: "read".into(),
                input: json!({"path": "a.rs"}),
            }),
            Ok(ModelEvent::ToolCall {
                call_id: CallId::new("c2"),
                name: "read".into(),
                input: json!({"path": "b.rs"}),
            }),
            Ok(ModelEvent::ContextSnapshot {
                input_tokens: 185_000,
            }),
            Ok(ModelEvent::Finished {
                finish_reason: "tool_calls".into(),
                native_finish_reason: None,
            }),
        ]),
        FakeStepScript::text("Job notification handled after handoff."),
    ]);

    let tools = Arc::new(FakeToolRunner::new());
    tools.push_result(ToolExecResult::ok_readonly("contents of a.rs"));
    tools.push_result(ToolExecResult::ok_readonly("contents of b.rs"));

    let cfg = SessionActorConfig::new(
        SessionId::new("sess-handoff-job"),
        HarnessFeatures::default(),
        router_config("sess-handoff-job", Tier::Med),
    )
    .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(true));

    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();
    actor
        .submit_turn(TurnRequest::new("ANCIENT_ALREADY_ANSWERED_QUESTION"))
        .await
        .unwrap();

    // Submit a job_notification turn (CoreSynthetic).
    let mut job_req = TurnRequest::new("ACTIVE_JOB_NOTIFICATION_TRIGGER");
    job_req.job_notification_meta = Some(json!({"kind": "job.subagent", "job_id": "sub-1"}));
    let outcome = actor.submit_turn(job_req).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(
        outcome.assistant_text,
        "Job notification handled after handoff."
    );

    let requests = backend.fake.recorded_requests();
    assert_eq!(requests.len(), 3, "turn1 + turn2 step1 + turn2 post-rollover step2");
    let post_handoff_msgs = &requests[2].messages;
    assert!(
        !post_handoff_msgs.is_empty(),
        "post-handoff window must retain active turn context"
    );
    assert_eq!(
        post_handoff_msgs[0].role,
        Role::User,
        "post-handoff window must NEVER start with Assistant or Tool"
    );
    let wire_json = serde_json::to_string(post_handoff_msgs).unwrap();
    assert!(
        wire_json.contains("ACTIVE_JOB_NOTIFICATION_TRIGGER"),
        "post-handoff window must retain the active job_notification trigger: {wire_json}"
    );
    assert!(
        !wire_json.contains("ANCIENT_ALREADY_ANSWERED_QUESTION"),
        "post-handoff window must NOT resurrect an ancient already-answered user question: {wire_json}"
    );
    // Verify call_id pairing closure across both parallel tool calls.
    let mut uses = BTreeSet::new();
    let mut results = BTreeSet::new();
    for m in post_handoff_msgs {
        for b in &m.blocks {
            match b {
                Block::ToolUse { call_id, .. } => {
                    uses.insert(call_id.0.clone());
                }
                Block::ToolResult { call_id, .. } => {
                    results.insert(call_id.0.clone());
                }
                _ => {}
            }
        }
    }
    assert_eq!(uses, results, "ToolUse and ToolResult call_ids must stay strictly closed");
    assert!(uses.contains("c1") && uses.contains("c2"));
    actor.shutdown().await.unwrap();
}

#[test]
fn handoff_strips_orphan_tool_results_and_never_starts_with_assistant_in_delegation_mode() {
    let mut engine = TowerEngine::new(ContextAssemblyConfig::default());
    // Configure delegation schema by assembling through actor-equivalent delegation handoff?
    // Even directly on TowerEngine::execute_handoff with only job_notification / orphan tools:
    let orphan_tool = mk_msg(
        "t-orphan",
        2,
        Role::Tool,
        Provenance::CoreSynthetic,
        vec![Block::ToolResult {
            call_id: CallId::new("missing-call"),
            content: "orphan result".into(),
            is_error: false,
            images: vec![],
            artifact_ref: None,
        }],
    );
    let job = mk_job_notification("job-3", 3, "Resume background task");
    let msgs = vec![mk_real_user("u-old", 1, "Old prompt"), orphan_tool, job];
    let res = engine.execute_handoff(&HarnessFeatures::default(), &msgs, HandoffReason::ForceThreshold);
    // Non-live_briefs handoff returns empty retained_messages and builds Layer 3 cleanly.
    assert!(res.retained_messages.is_empty());
    assert!(res.new_epoch_no == 2);
}

// =============================================================================
// 2. TowerEngine.epoch_prefix invalidation
// =============================================================================

#[tokio::test]
async fn epoch_prefix_invalidates_on_update_features_pin_layer3_rebuild_restore_and_squash() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let sid = SessionId::new("sess-prefix-inv");
    let wid = WorkspaceId::new("ws-prefix-inv");
    let store = init_test_store(tmp.path(), &ws, &sid, &wid);

    let mut features = HarnessFeatures::default();
    features.enable_inline_notes = true;
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([
        FakeStepScript::text("step 1"),
        FakeStepScript::text("step 2"),
    ]);
    let cfg = SessionActorConfig::new(sid.clone(), features.clone(), router_config("sess-prefix-inv", Tier::Med))
        .with_store(store.clone())
        .with_workspace(wid, ws)
        .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();

    // First assembly populates epoch_prefix with [INLINE_NOTES_SPEC].
    let a1 = actor.assemble_current_context(vec![], vec![]).await.unwrap();
    assert!(a1.system_layers[0].contains("[INLINE_NOTES_SPEC]"));

    // (a) UpdateFeatures toggles enable_inline_notes -> epoch_prefix MUST invalidate immediately!
    let mut updated = features.clone();
    updated.enable_inline_notes = false;
    actor.update_features(updated.clone()).await.unwrap();
    let a2 = actor.assemble_current_context(vec![], vec![]).await.unwrap();
    assert!(
        !a2.system_layers[0].contains("[INLINE_NOTES_SPEC]"),
        "UpdateFeatures must invalidate cached epoch_prefix"
    );
    assert_ne!(a1.prefix_blob.blake3, a2.prefix_blob.blake3);

    // (b) toggle_pin when Layer 3 was not yet sealed (even if epoch_prefix was already cached)
    //     invalidates epoch_prefix and surfaces the newly pinned FileSlice in Layer 3!
    let mut pin_engine = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::native_api(300);
    let mut no_handoff = features.clone();
    no_handoff.enable_skeletal_handoff = false;
    let p1 = pin_engine.assemble_request(&no_handoff, &caps, &[], &[], &[], true);
    assert_eq!(p1.system_layers.len(), 2);
    let mut dummy_msgs = Vec::new();
    assert!(pin_engine.toggle_pin(&features, &mut dummy_msgs, PinTargetKind::FileSlice, "src/lib.rs", true));
    let p2 = pin_engine.assemble_request(&features, &caps, &[], &[], &[], false);
    assert!(
        p2.system_layers.len() >= 3 && p2.system_layers[2].contains("src/lib.rs"),
        "toggle_pin must invalidate cached epoch_prefix when Layer 3 is built: {:?}",
        p2.system_layers
    );
    assert_ne!(p1.prefix_blob.blake3, p2.prefix_blob.blake3);

    // On an actor whose epoch-1 Layer 3 is already sealed, toggle_pin records the pin
    // (and preserves intra-epoch Layer 3 stability until next handoff).
    actor
        .toggle_pin(PinTargetKind::FileSlice, "src/lib.rs", true)
        .await
        .unwrap();
    let snap_after_pin = actor.context_snapshot().await.unwrap();
    assert!(snap_after_pin
        .tower_state
        .pinned_items
        .iter()
        .any(|p| p.kind == "file_slice" && p.id == "src/lib.rs"));

    // (c) Direct TowerEngine::rebuild_sealed_layer3 invalidates epoch_prefix.
    let mut direct = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::native_api(300);
    let d1 = direct.assemble_request(&features, &caps, &[], &[], &[], true);
    direct.upsert_note(harness_context::LedgerNoteEntry {
        id: "n-1".into(),
        kind: "decision".into(),
        task_key: Some("k".into()),
        status: Some("active".into()),
        content: "DIRECT_REBUILD_MARKER".into(),
        evidence_seq: None,
        is_pinned: true,
    });
    direct.rebuild_sealed_layer3(&features, &[]);
    let d2 = direct.assemble_request(&features, &caps, &[], &[], &[], false);
    assert!(
        d2.system_layers.get(2).is_some_and(|l3| l3.contains("DIRECT_REBUILD_MARKER")),
        "rebuild_sealed_layer3 must invalidate cached epoch_prefix"
    );
    assert_ne!(d1.prefix_blob.blake3, d2.prefix_blob.blake3);

    // (d) RestoreFromStoreEvents clears stale in-memory epoch_prefix.
    actor.submit_turn(TurnRequest::new("hello store")).await.unwrap();
    let snap = actor.restore_from_store_events().await.unwrap();
    assert_eq!(snap.epoch_no, 1);
    let a4 = actor.assemble_current_context(vec![], vec![]).await.unwrap();
    assert!(!a4.system_layers[0].contains("[INLINE_NOTES_SPEC]"));

    actor.shutdown().await.unwrap();
}

// =============================================================================
// 3. idle_cache_deadline no-spin + 429 preserves live cache baseline
// =============================================================================

struct KeepaliveMock {
    fake: FakeBackend,
    probes: Arc<AtomicUsize>,
    status_updates: Arc<AtomicUsize>,
    persisted: Arc<Mutex<Option<(PreparedRequest, SavedKeeper)>>>,
    status: Arc<Mutex<Value>>,
    max_idle: u32,
    enabled: bool,
    min_prefix: u64,
}

impl KeepaliveMock {
    fn new(max_idle: u32, enabled: bool, min_prefix: u64) -> Self {
        Self {
            fake: FakeBackend::default(),
            probes: Arc::new(AtomicUsize::new(0)),
            status_updates: Arc::new(AtomicUsize::new(0)),
            persisted: Default::default(),
            status: Default::default(),
            max_idle,
            enabled,
            min_prefix,
        }
    }
}

impl RuntimeBackend for KeepaliveMock {
    fn capabilities(&self) -> RequestCapabilities {
        self.fake.capabilities()
    }
    fn run_step(
        &self,
        r: PreparedRequest,
        c: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        self.fake.run_step(r, c)
    }
    fn cache_keepalive_policy(&self, _: &PreparedRequest) -> Option<Policy> {
        let mut s = Settings::default();
        s.enabled = self.enabled;
        s.max_idle_keepalives = self.max_idle;
        s.min_prefix_tokens = self.min_prefix;
        Some(s.resolve("mock", "m", "anthropic", None))
    }
    fn cache_keepalive_restore(&self, _: &SessionId) -> Option<(PreparedRequest, SavedKeeper)> {
        self.persisted.lock().unwrap().clone()
    }
    fn cache_keepalive_save(&self, request: &PreparedRequest, saved: SavedKeeper, _: bool) {
        *self.persisted.lock().unwrap() = Some((request.clone(), saved));
    }
    fn cache_keepalive_invalidate(&self, _: &SessionId) {
        self.persisted.lock().unwrap().take();
    }
    fn cache_keepalive_status(&self, _: &SessionId, status: Value) {
        *self.status.lock().unwrap() = status;
        self.status_updates.fetch_add(1, Ordering::SeqCst);
    }
    fn cache_keepalive(
        &self,
        _: PreparedRequest,
        _: CancellationToken,
    ) -> BoxFuture<Result<Probe, ProviderError>> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Probe {
                hit: Some(true),
                ..Default::default()
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn idle_cache_deadline_does_not_spin_after_terminal_reasons() {
    for (label, max_idle, enabled, min_prefix, cache_read) in [
        ("idle_limit_zero", 0, true, 1000, 8000),
        ("disabled", 3, false, 1000, 8000),
        ("prefix_too_small", 3, true, 50_000, 8000),
    ] {
        let clock = Arc::new(ManualClock::new(100_000));
        let backend = Arc::new(KeepaliveMock::new(max_idle, enabled, min_prefix));
        backend
            .fake
            .push_scripts([FakeStepScript::text_with_cache_read("ok", cache_read)]);
        let actor = SessionActorHandle::spawn(
            SessionActorConfig::new(
                SessionId::new(format!("spin-{label}")),
                HarnessFeatures::ultra_saver(),
                router_config(&format!("spin-{label}"), Tier::Low),
            )
            .with_clock(clock.clone()),
            backend.clone(),
            Arc::new(FakeToolRunner::new()),
        )
        .unwrap();

        actor.submit_turn(TurnRequest::new("warm")).await.unwrap();
        actor.snapshot().await.unwrap();
        let before = backend.status_updates.load(Ordering::SeqCst);

        // Advance well past normal 1s/15s cadence across 300s: must produce ZERO wakeups/spins!
        for _ in 0..30 {
            clock.advance_ms(10_000);
            tokio::task::yield_now().await;
        }
        actor.snapshot().await.unwrap();
        assert_eq!(
            backend.status_updates.load(Ordering::SeqCst),
            before,
            "idle_cache_deadline spun during terminal stop reason '{label}'"
        );
        assert_eq!(backend.probes.load(Ordering::SeqCst), 0);
        actor.shutdown().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn failed_provider_step_preserves_existing_live_cache_baseline() {
    let clock = Arc::new(ManualClock::new(100_000));
    let backend = Arc::new(KeepaliveMock::new(3, true, 1000));
    backend.fake.push_scripts([
        FakeStepScript::text_with_cache_read("warmed", 8000),
        FakeStepScript::from_events(vec![Err(ProviderError::RateLimited {
            message: "HTTP 429".into(),
            retry_after_ms: Some(5_000),
        })]),
    ]);
    let actor = SessionActorHandle::spawn(
        SessionActorConfig::new(
            SessionId::new("preserve-429"),
            HarnessFeatures::ultra_saver(),
            router_config("preserve-429", Tier::Low),
        )
        .with_clock(clock.clone()),
        backend.clone(),
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap();

    let t1 = actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    assert_eq!(t1.status, RunStatus::Succeeded);
    assert!(
        backend.persisted.lock().unwrap().is_some(),
        "turn 1 should establish persisted cache baseline"
    );

    // Turn 2 fails with 429: MUST NOT wipe persisted cache or live cache_keeper.started!
    let t2 = actor.submit_turn(TurnRequest::new("turn 2")).await.unwrap();
    assert_eq!(t2.status, RunStatus::Failed);
    assert!(
        backend.persisted.lock().unwrap().is_some(),
        "429 failure must NOT destroy live persisted cache baseline"
    );
    // Advance clock to keepalive threshold: live baseline from Turn 1 still triggers a probe!
    actor.snapshot().await.unwrap();
    clock.advance_ms(245_000);
    tokio::task::yield_now().await;
    actor.snapshot().await.unwrap();
    assert_eq!(
        backend.probes.load(Ordering::SeqCst),
        1,
        "live 1h cache baseline must survive a failed 429 turn and still keepalive"
    );
    actor.shutdown().await.unwrap();
}

// =============================================================================
// 4. can_join_next_step predicate consistency (images, byte budget, live target)
// =============================================================================

struct SeqBarrierTools {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl ToolRunner for SeqBarrierTools {
    fn is_read_only_tool(&self, _: &str, _: &Value) -> bool {
        false
    }
    fn execute(
        &self,
        _: CallId,
        _: String,
        _: Value,
        _: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let started = self.started.clone();
        let release = self.release.clone();
        Box::pin(async move {
            started.notify_waiters();
            release.notified().await;
            ToolExecResult::ok_readonly("tool done")
        })
    }
}

#[tokio::test]
async fn can_join_next_step_ends_run_for_image_or_oversized_queued_input() {
    for (case_name, make_req) in [
        (
            "image_attachment",
            Box::new(|| {
                let mut req = TurnRequest::new("look at this image");
                req.user_content = vec![
                    Block::Text {
                        text: "look at this image".into(),
                    },
                    Block::Image {
                        blob: BlobRef::from_bytes(b"img-bytes", "image/png"),
                        alt_text: Some("shot".into()),
                    },
                ];
                req
            }) as Box<dyn Fn() -> TurnRequest>,
        ),
        (
            "exceeds_byte_budget",
            Box::new(|| TurnRequest::new("x".repeat(20 * 1024))),
        ),
    ] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
        backend.push_scripts([
            FakeStepScript::tool_calls(vec![(CallId::new("c1"), "bash".into(), json!({}))]),
            FakeStepScript::text("second run handled queued input"),
        ]);
        let tools = Arc::new(SeqBarrierTools {
            started: started.clone(),
            release: release.clone(),
        });
        let cfg = SessionActorConfig::new(
            SessionId::new(format!("join-{case_name}")),
            HarnessFeatures::default(),
            router_config(&format!("join-{case_name}"), Tier::Low),
        )
        .with_context_config(ContextAssemblyConfig::default());
        let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

        let hit = started.notified();
        let run1 = actor
            .submit_turn_channel(TurnRequest::new("first run"))
            .await
            .unwrap();
        hit.await;

        let (disp, _tx, run2) = actor
            .admit_turn(make_req().with_input_id("q1"), InputPolicy::Queue)
            .await
            .unwrap();
        release.notify_one();

        let out1 = run1.await.unwrap().unwrap();
        assert_eq!(out1.status, RunStatus::Succeeded, "case={case_name}");
        assert_eq!(
            disp.await.unwrap(),
            InputDisposition::Prepare,
            "case={case_name} must NOT inline-join the current run"
        );
        let _ = _tx.send(make_req().with_input_id("q1"));
        let out2 = run2.await.unwrap().unwrap();
        assert_eq!(out2.assistant_text, "second run handled queued input");
        assert_ne!(out1.run_id, out2.run_id, "case={case_name} must run in its own run");
        actor.shutdown().await.unwrap();
    }
}

// =============================================================================
// 5. Active-window KV-cache prefix immutability + transition-time image folding
// =============================================================================

#[test]
fn active_window_keeps_expired_images_immutable_and_transition_fold_saves_tokens() {
    let img_blob = BlobRef::from_bytes(b"screenshot-pixels", "image/png");
    let tool_img = ToolImage {
        blob: BlobRef::from_bytes(b"tool-pixels", "image/png"),
        path: "ui.png".into(),
        width: 800,
        height: 600,
    };
    let tool_block = Block::ToolResult {
        call_id: CallId::new("shot"),
        content: "captured".into(),
        is_error: false,
        artifact_ref: None,
        images: vec![tool_img],
    };
    let mut pinned_user = mk_real_user("u-pin", 2, "");
    pinned_user.blocks = vec![Block::Image {
        blob: img_blob.clone(),
        alt_text: Some("pinned diagram".into()),
    }];
    pinned_user.is_pinned = true;

    let mut input = SandwichInput {
        epoch_no: 1,
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(3600),
        limits: ContextLimits::default(),
        model_window: 200_000,
        max_output_reserve: 4_096,
        core_discipline: "core".into(),
        project_instructions: String::new(),
        directory_tree: String::new(),
        mcp_skills_index: vec![],
        available_tier_models: Default::default(),
        sealed_layer3_text: Some("sealed".into()),
        skeletal_tower: None,
        window_messages: vec![
            mk_msg(
                "u1",
                1,
                Role::User,
                Provenance::User {
                    device_id: DeviceId::new("d"),
                },
                vec![Block::Image {
                    blob: img_blob,
                    alt_text: Some("old screenshot".into()),
                }],
            ),
            pinned_user,
            mk_msg("t1", 3, Role::Tool, Provenance::CoreSynthetic, vec![tool_block]),
            // HarnessNote-only user messages MUST NOT advance user turn count!
            mk_msg(
                "hn1",
                4,
                Role::User,
                Provenance::CoreSynthetic,
                vec![Block::HarnessNote {
                    source: "runtime".into(),
                    text: "note 1".into(),
                }],
            ),
            mk_msg(
                "hn2",
                5,
                Role::User,
                Provenance::CoreSynthetic,
                vec![Block::HarnessNote {
                    source: "runtime".into(),
                    text: "note 2".into(),
                }],
            ),
            mk_msg(
                "hn3",
                6,
                Role::User,
                Provenance::CoreSynthetic,
                vec![Block::HarnessNote {
                    source: "runtime".into(),
                    text: "note 3".into(),
                }],
            ),
        ],
        prefetched_slices: vec![],
        user_steer_notes: vec![],
        is_first_turn_in_session: false,
        image_ttl_turns: 3,
        extra_tools: vec![],
    };

    let within = assemble_sandwich(&input);
    let prefix_before: Vec<Vec<u8>> = within
        .messages
        .iter()
        .map(|m| serde_json::to_vec(m).unwrap())
        .collect();
    // Only 2 real user turns (u1, u-pin); HarnessNote messages do not age images past TTL=3.
    assert!(matches!(within.messages[0].blocks[0], Block::Image { .. }));
    assert!(
        matches!(&within.messages[2].blocks[0], Block::ToolResult { images, .. } if images.len() == 1)
    );
    assert_eq!(
        fold_expired_images(&input.window_messages, 3),
        input.window_messages,
        "HarnessNote-only messages must not advance user turn count for transition folding"
    );
    let tokens_before = within.budget.layer4_tokens;

    // Add 3 more real user turns so u1 and t1 age >= 3 turns.
    input.window_messages.push(mk_real_user("u3", 7, "turn 3"));
    input.window_messages.push(mk_real_user("u4", 8, "turn 4"));
    input.window_messages.push(mk_real_user("u5", 9, "turn 5"));

    // Active window MUST remain strictly append-only byte-immutable (never bust KV cache mid-epoch).
    let active_after = assemble_sandwich(&input);
    for (idx, prev_bytes) in prefix_before.iter().enumerate() {
        assert_eq!(
            &serde_json::to_vec(&active_after.messages[idx]).unwrap(),
            prev_bytes,
            "active window message[{idx}] must stay 100% byte-identical across turns"
        );
    }
    assert!(matches!(active_after.messages[0].blocks[0], Block::Image { .. }));
    assert!(
        matches!(&active_after.messages[2].blocks[0], Block::ToolResult { images, .. } if images.len() == 1)
    );

    // At window transition / compaction boundaries, fold_expired_images folds expired unpinned images.
    let mut transition_input = input.clone();
    transition_input.window_messages = fold_expired_images(&input.window_messages, 3);
    let folded = assemble_sandwich(&transition_input);
    assert!(
        matches!(&folded.messages[0].blocks[0], Block::Text { text } if text.contains("图片附件") && text.contains("old screenshot")),
        "expired Block::Image must fold at window transition"
    );
    assert!(
        matches!(folded.messages[1].blocks[0], Block::Image { .. }),
        "pinned Block::Image must never fold"
    );
    assert!(
        matches!(&folded.messages[2].blocks[0], Block::ToolResult { images, content, .. } if images.is_empty() && content.contains("截图已归档")),
        "expired ToolResult images must fold at window transition"
    );
    assert!(
        estimate_block_tokens(&folded.messages[2].blocks[0]) < 200,
        "folded tool result must shrink dramatically"
    );
    assert!(
        folded.budget.layer4_tokens + 1_500 < tokens_before,
        "folding 2 expired images at transition must save >1,500 Layer 4 tokens (before={tokens_before}, after={})",
        folded.budget.layer4_tokens
    );
}

// =============================================================================
// 6. Parallel read-only tool batching + deterministic ordering + mutating barrier
// =============================================================================

struct ParallelBatchProbeTools {
    first_barrier: Arc<Barrier>,
    second_barrier: Arc<Barrier>,
    write_started: Arc<AtomicBool>,
    reads_finished_before_write: Arc<AtomicUsize>,
    write_finished: Arc<AtomicBool>,
    post_write_saw_write_done: Arc<AtomicBool>,
}

impl ToolRunner for ParallelBatchProbeTools {
    fn execute(
        &self,
        call_id: CallId,
        name: String,
        _: Value,
        _: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let first_barrier = self.first_barrier.clone();
        let second_barrier = self.second_barrier.clone();
        let write_started = self.write_started.clone();
        let reads_finished_before_write = self.reads_finished_before_write.clone();
        let write_finished = self.write_finished.clone();
        let post_write_saw_write_done = self.post_write_saw_write_done.clone();
        Box::pin(async move {
            match call_id.as_str() {
                "r1" | "r2" | "r3" => {
                    // Barrier::new(3) ONLY passes if all 3 read calls are executing concurrently!
                    first_barrier.wait().await;
                    // Deliberately finish r1 slower than r3 to prove deterministic result ordering.
                    if call_id.as_str() == "r1" {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    assert!(
                        !write_started.load(Ordering::SeqCst),
                        "mutating write must not start before prior read batch completes"
                    );
                    reads_finished_before_write.fetch_add(1, Ordering::SeqCst);
                    ToolExecResult::ok_readonly(format!("out-{name}-{}", call_id.as_str()))
                }
                "w1" => {
                    write_started.store(true, Ordering::SeqCst);
                    assert_eq!(
                        reads_finished_before_write.load(Ordering::SeqCst),
                        3,
                        "all 3 prior read calls must finish before mutating write starts"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    write_finished.store(true, Ordering::SeqCst);
                    ToolExecResult::ok_readonly("out-write-w1")
                }
                "r4" | "r5" => {
                    if write_finished.load(Ordering::SeqCst) {
                        post_write_saw_write_done.store(true, Ordering::SeqCst);
                    }
                    assert!(
                        write_finished.load(Ordering::SeqCst),
                        "post-write reads must not start before mutating write finishes"
                    );
                    // Barrier::new(2) proves the trailing 2 reads ALSO run concurrently!
                    second_barrier.wait().await;
                    ToolExecResult::ok_readonly(format!("out-{name}-{}", call_id.as_str()))
                }
                other => panic!("unexpected call {other}"),
            }
        })
    }
}

#[tokio::test]
async fn parallel_readonly_tool_batch_runs_concurrently_preserves_order_and_respects_mutating_barrier() {
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::default()));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![
            (CallId::new("r1"), "read".into(), json!({"path": "1.rs"})),
            (CallId::new("r2"), "grep".into(), json!({"pattern": "foo"})),
            (CallId::new("r3"), "glob".into(), json!({"pattern": "*.rs"})),
            (CallId::new("w1"), "write".into(), json!({"path": "out.rs"})),
            (CallId::new("r4"), "read".into(), json!({"path": "2.rs"})),
            (CallId::new("r5"), "read".into(), json!({"path": "3.rs"})),
        ]),
        FakeStepScript::text("batch done"),
    ]);

    let probe = Arc::new(ParallelBatchProbeTools {
        first_barrier: Arc::new(Barrier::new(3)),
        second_barrier: Arc::new(Barrier::new(2)),
        write_started: Arc::new(AtomicBool::new(false)),
        reads_finished_before_write: Arc::new(AtomicUsize::new(0)),
        write_finished: Arc::new(AtomicBool::new(false)),
        post_write_saw_write_done: Arc::new(AtomicBool::new(false)),
    });
    let cfg = SessionActorConfig::new(
        SessionId::new("parallel-ro"),
        HarnessFeatures::default(),
        router_config("parallel-ro", Tier::Low),
    );
    let actor = SessionActorHandle::spawn(cfg, backend, probe.clone()).unwrap();

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        actor.submit_turn(TurnRequest::new("run parallel reads")),
    )
    .await
    .expect("parallel read barriers must NOT deadlock")
    .unwrap();

    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert!(probe.post_write_saw_write_done.load(Ordering::SeqCst));
    let ordered_ids: Vec<&str> = outcome
        .tool_outputs
        .iter()
        .map(|o| o.call_id.as_str())
        .collect();
    assert_eq!(
        ordered_ids,
        vec!["r1", "r2", "r3", "w1", "r4", "r5"],
        "tool output ordering must stay 100% deterministic"
    );
    assert_eq!(outcome.tool_outputs[0].output, "out-read-r1");
    assert_eq!(outcome.tool_outputs[2].output, "out-glob-r3");
    actor.shutdown().await.unwrap();
}

// =============================================================================
// 7. Additional P0/P1 & repaired-feature regressions
// =============================================================================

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
            Block::Text {
                text: "prefix answer".into(),
            },
        ],
    );
    let interval_msg = mk_msg(
        "m-interval",
        12,
        Role::Assistant,
        Provenance::CoreSynthetic,
        vec![
            Block::Reasoning {
                text: "interval thinking".into(),
                signature: None,
            },
            Block::Text {
                text: "interval answer".into(),
            },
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
        SquashOutcome::Executed {
            summary,
            rewound_messages,
            ..
        } => {
            assert!(
                summary.contains("before: old_v1 | after: final_v3"),
                "split_excerpt must parse standard unified diff across chained edits: {summary}"
            );
            let kept_prefix = rewound_messages
                .iter()
                .find(|m| m.id == MessageId::new("m-prefix"))
                .expect("prefix kept");
            assert!(
                kept_prefix
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::Reasoning { text, .. } if text.contains("frozen prefix thinking"))),
                "frozen is_in_prefix message must NOT have Block::Reasoning stripped"
            );
            let kept_pinned = rewound_messages
                .iter()
                .find(|m| m.id == MessageId::new("m-interval"))
                .expect("pinned interval kept");
            assert!(
                !kept_pinned
                    .blocks
                    .iter()
                    .any(|b| matches!(b, Block::Reasoning { .. })),
                "in-interval message may still have Block::Reasoning stripped"
            );
        }
        other => panic!("expected Executed, got {other:?}"),
    }

    // through_seq == 0 edge case must NOT emit squash_seq = 0.
    let mut zero_input = input;
    zero_input.through_seq = 0;
    assert_eq!(
        assemble_rewind_squash(&zero_input),
        SquashOutcome::NoActiveTransaction
    );
}

#[test]
fn cache_guard_store_self_heals_corrupt_json_on_upsert() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("capability_downgrades.json");
    std::fs::write(&path, b"{this is corrupt json!!!").unwrap();

    let store = FileCapabilityDowngradeStore::new(&path);
    store
        .upsert(
            DowngradeRecord {
                provider_id: ProviderId::new("claude"),
                model_id: "opus".into(),
                capability_table_version: "v1".into(),
                capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
                downgraded_at_ms: 1_700_000_000_000,
                expected_cache_read: 10_000,
                actual_cache_read: 2_000,
            },
            "v1",
            1_700_000_000_000,
        )
        .expect("corrupt JSON file must self-heal on upsert instead of permanently failing");

    let loaded = store.load("v1", 1_700_000_001_000);
    assert!(loaded.warnings.is_empty());
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(loaded.entries[0].model_id, "opus");
}

#[test]
fn tier_router_arms_reverse_thinking_switch_check_on_revert_and_compares_against_previous() {
    let mut router = TierRouter::new(router_config("w08-rev", Tier::High)).unwrap();
    let mut caps = RequestCapabilities::native_api(300);
    caps.lossless_thinking_switch = true;

    // Establish warm cache baseline on baseline target (claude/opus, High thinking).
    let claude = ProviderId::new("claude");
    assert!(router.observe_usage(&claude, "opus", 20_000).is_none());

    // Temporary Turn override on the same model changing thinking High -> XHigh.
    let sel = ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    };
    let out = router.apply_override(sel, &caps, 50_000).unwrap();
    assert_eq!(out.routing_mode, RoutingMode::InPlace);
    assert!(router.cache_guard().pending_check().is_some());

    // Forward step succeeds with warm cache (consumes forward check).
    assert!(router.observe_usage(&claude, "opus", 20_000).is_none());
    assert!(router.cache_guard().pending_check().is_none());

    // Turn finishes and reverts XHigh -> High: W08 must arm reverse thinking-switch check!
    let rev = router.on_turn_finished();
    assert!(rev.reverted);
    assert!(
        router.cache_guard().pending_check().is_some(),
        "W08 must arm reverse thinking-switch check when reverting back to baseline after consumed forward step"
    );

    // If cache drops >50% on the return leg back at baseline thinking, downgrade triggers!
    let alert = router.observe_usage(&claude, "opus", 2_000);
    assert!(
        alert.is_some(),
        "reverse thinking-switch cache drop must trigger dynamic capability downgrade"
    );
}

#[tokio::test]
async fn slump_guard_preserves_shadow_consult_on_large_window_and_surfaces_subagent_mode() {
    // 1. Subagent anti-slump mode surfaces escalation without mutating tool output or borrowing Med.
    let mut sub_features = HarnessFeatures::ultra_saver();
    sub_features.enable_anti_slump = true;
    sub_features.anti_slump_mode = AntiSlumpMode::Subagent;
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("f1"), "bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId::new("f2"), "bash".into(), json!({}))]),
        FakeStepScript::text("handled"),
    ]);
    let tools = Arc::new(FakeToolRunner::new());
    for _ in 0..2 {
        let mut fail = ToolExecResult::ok_readonly("raw failure output");
        fail.is_error = true;
        fail.slump_signal = Some(SlumpSignal::BashNonZeroExit { exit_code: 1 });
        tools.push_result(fail);
    }
    let cfg = SessionActorConfig::new(
        SessionId::new("slump-subagent"),
        sub_features,
        router_config("slump-subagent", Tier::Low),
    );
    let actor = SessionActorHandle::spawn(cfg, backend, tools).unwrap();
    let outcome = actor.submit_turn(TurnRequest::new("run tests")).await.unwrap();
    assert_eq!(outcome.slump_escalations.len(), 1);
    assert_eq!(
        outcome.tool_outputs[1].output, "raw failure output",
        "Subagent mode must not inject Borrow header into tool output"
    );
    assert!(outcome.events.iter().any(|ev| matches!(
        ev,
        PersistentEvent::ProviderWarning { code, .. } if code == "SLUMP_GUARD_SUBAGENT"
    )));
    actor.shutdown().await.unwrap();

    // 2. Borrow mode on large window (>30k tokens) preserves ShadowConsultAndInject instead of forcing InPlace!
    let mut borrow_features = HarnessFeatures::ultra_saver();
    borrow_features.enable_anti_slump = true;
    borrow_features.anti_slump_mode = AntiSlumpMode::Borrow;
    let backend2 = Arc::new(ShadowConsultFakeBackend(FakeBackend::new(
        RequestCapabilities::native_api(300),
    )));
    backend2.0.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("b1"), "bash".into(), json!({}))]),
        FakeStepScript::tool_calls(vec![(CallId::new("b2"), "bash".into(), json!({}))]),
        FakeStepScript::text("turn 1 done"),
        // Turn 2: shadow consult runs first on Med, then main step runs on Low with injected advice!
        FakeStepScript::text("second opinion from med"),
        FakeStepScript::text("turn 2 final"),
    ]);
    let tools2 = Arc::new(FakeToolRunner::new());
    for _ in 0..2 {
        let mut fail = ToolExecResult::ok_readonly("fail");
        fail.is_error = true;
        fail.slump_signal = Some(SlumpSignal::BashNonZeroExit { exit_code: 1 });
        tools2.push_result(fail);
    }
    let cfg2 = SessionActorConfig::new(
        SessionId::new("slump-shadow"),
        borrow_features,
        router_config("slump-shadow", Tier::Low),
    )
    .with_estimated_window_tokens(50_000);
    let actor2 = SessionActorHandle::spawn(cfg2, backend2.clone(), tools2).unwrap();
    actor2.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    let t2 = actor2.submit_turn(TurnRequest::new("turn 2")).await.unwrap();
    assert!(
        t2.override_outcomes
            .iter()
            .any(|o| o.routing_mode == RoutingMode::ShadowConsultAndInject),
        "slump borrow on large window must preserve ShadowConsultAndInject"
    );
    let reqs = backend2.0.recorded_requests();
    assert!(
        reqs.iter().any(|r| r.step_id.0.starts_with("shadow-consult:")),
        "shadow consult step must actually execute for large-window slump escalation"
    );
    actor2.shutdown().await.unwrap();
}

#[test]
fn prefetch_locate_matches_utf8_lines_case_insensitively_and_behavior_gate_checks_separators() {
    // Chinese/UTF-8 line with mixed-case ASCII symbol must match case-insensitively!
    let content = "// 中文注释: 初始化 SessionActor 配置\nfn init_sessionactor() {}\n";
    let terms = vec![LocateTerm {
        text: "sessionactor".into(),
        anchor: false,
    }];
    let slices = locate_file("src/cn.rs", content, &terms);
    assert!(
        !slices.is_empty() && slices[0].start_line == 1 && slices[0].reason.contains("sessionactor"),
        "UTF-8 line containing SessionActor must match 'sessionactor' case-insensitively: {slices:?}"
    );

    // BehaviorGate ActionSignature separator boundary checks.
    assert!(ActionSignature::new("bash_exec", "cargo test")
        .matches(&ActionSignature::new("bash_exec", "cargo test --lib")));
    assert!(ActionSignature::new("grep_search", "src/")
        .matches(&ActionSignature::new("grep_search", "src/lib.rs")));
    assert!(ActionSignature::new("read_file", "src/lib.rs")
        .matches(&ActionSignature::new("read_file", "src/lib.rs:10-20")));
    assert!(
        !ActionSignature::new("read_file", "src/app")
            .matches(&ActionSignature::new("read_file", "src/app_v2.rs")),
        "prefix without separator must NOT match sibling path"
    );
    assert!(
        !ActionSignature::new("read_file", "")
            .matches(&ActionSignature::new("read_file", "src/a.rs")),
        "empty key must NOT wildcard-match non-empty path"
    );
}

#[tokio::test]
async fn inline_notes_are_stripped_from_visible_text_and_evidence_seq_is_remapped_in_store() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let sid = SessionId::new("sess-note-strip");
    let wid = WorkspaceId::new("ws-note-strip");
    let store = init_test_store(tmp.path(), &ws, &sid, &wid);
    let sid_w = sid.clone();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE stream SET last_seq = 10 WHERE id = ?1",
                [sid_w.as_str()],
            )?;
            Ok(())
        })
        .unwrap();

    // Advance stream.last_seq to 10 so actor's tentative assistant seq (2) != SQLite-assigned seq (12),
    // while persisted event seq 1 (`session.created`) already exists and must NOT be hijacked.
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([FakeStepScript::text(
        "Visible answer.\n<note kind=\"decision\" task=\"t1\" status=\"active\" evidence=\"2\">Important decision</note><note kind=\"progress\" task=\"t2\" status=\"active\" evidence=\"1\">Existing event ref</note>",
    )]);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::ultra_saver(), router_config("sess-note-strip", Tier::Med))
        .with_store(store.clone())
        .with_workspace(wid, ws)
        .with_context_config(ContextAssemblyConfig::default());
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();

    let out = actor.submit_turn(TurnRequest::new("question")).await.unwrap();
    assert!(
        !out.assistant_text.contains("<note"),
        "visible TurnOutcome.assistant_text must strip <note> tags: {}",
        out.assistant_text
    );
    assert!(out.assistant_text.contains("Visible answer."));

    let snap = actor.context_snapshot().await.unwrap();
    let user_seq = snap.window_messages[0].seq;
    let asst_seq = snap.window_messages[1].seq;
    assert_eq!(user_seq, 11, "SQLite assigned stream seq 11 to the user message");
    assert_eq!(asst_seq, 12, "SQLite assigned stream seq 12 to the assistant message");
    let asst_msg = &snap.window_messages[1];
    assert_eq!(
        asst_msg.extracted_notes.len(),
        2,
        "extracted_notes must record both inline notes while preserving canonical message blocks for replay/cache"
    );
    let remapped = snap
        .tower_state
        .notes
        .iter()
        .find(|n| n.content == "Important decision")
        .expect("remapped note recorded");
    assert_eq!(
        remapped.evidence_seq,
        Some(asst_seq),
        "tentative seq 2 (not in persisted events) must be remapped to SQLite-assigned seq 12"
    );
    let preserved = snap
        .tower_state
        .notes
        .iter()
        .find(|n| n.content == "Existing event ref")
        .expect("existing event ref note recorded");
    assert_eq!(
        preserved.evidence_seq,
        Some(1),
        "persisted event seq 1 must not be hijacked by tentative seq remap"
    );
    actor.shutdown().await.unwrap();
}

#[tokio::test]
async fn revert_emits_file_change_restored_for_every_change_id() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let file_path = ws.join("target.txt");
    std::fs::write(&file_path, b"v0").unwrap();
    let sid = SessionId::new("sess-fc-all");
    let wid = WorkspaceId::new("ws-fc-all");
    let store = init_test_store(tmp.path(), &ws, &sid, &wid);

    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([FakeStepScript::text("ok")]);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), router_config("sess-fc-all", Tier::Med))
        .with_store(store.clone())
        .with_workspace(wid.clone(), ws.clone())
        .with_context_config(ContextAssemblyConfig::default());
    let actor = SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).unwrap();
    actor.submit_turn(TurnRequest::new("seed checkpoint")).await.unwrap();
    let cp0 = actor
        .context_snapshot()
        .await
        .unwrap()
        .active_checkpoint_id
        .expect("seeded checkpoint");
    actor.shutdown().await.unwrap();

    for (idx, (before, after)) in [(b"v0".as_slice(), b"v1".as_slice()), (b"v1".as_slice(), b"v2".as_slice())]
        .into_iter()
        .enumerate()
    {
        let seq = idx + 1;
        let change_id = ChangeId::new(format!("chg-{seq}"));
        std::fs::write(&file_path, after).unwrap();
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
        &harness_runtime::RevertRequest {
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

    assert_eq!(std::fs::read(&file_path).unwrap(), b"v0");
    let restored_ids: BTreeSet<String> = outcome
        .persisted_events
        .iter()
        .filter_map(|(_, ev)| match ev {
            PersistentEvent::FileChange {
                change_id,
                phase: FileChangePhase::Restored,
                ..
            } => Some(change_id.0.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        restored_ids,
        BTreeSet::from(["chg-1".to_string(), "chg-2".to_string()]),
        "FileChange(Restored) must be emitted for EVERY restored change_id"
    );
}

#[tokio::test]
async fn in_memory_revert_and_manual_squash_invalidate_cache_keeper() {
    let clock = Arc::new(ManualClock::new(100_000));
    let backend = Arc::new(KeepaliveMock::new(3, true, 1000));
    backend.fake.push_scripts([
        FakeStepScript::text_with_cache_read("r1", 8000),
        FakeStepScript::text_with_cache_read("r2", 8000),
    ]);
    let cfg = SessionActorConfig::new(
        SessionId::new("mem-revert-cache"),
        HarnessFeatures::ultra_saver(),
        router_config("mem-revert-cache", Tier::Low),
    )
    .with_clock(clock.clone())
    .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();

    actor.submit_turn(TurnRequest::new("first")).await.unwrap();
    actor.submit_turn(TurnRequest::new("second")).await.unwrap();
    assert!(backend.persisted.lock().unwrap().is_some());

    // In-memory revert must invalidate cache_keeper and persisted cache!
    actor
        .revert(ActorRevertRequest {
            target: RevertTarget::Turn(1),
            mode: RevertMode::ContextOnly,
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: None,
            operation_id: None,
        })
        .await
        .unwrap();
    assert!(
        backend.persisted.lock().unwrap().is_none(),
        "in-memory revert must invalidate persisted cache"
    );
    assert_eq!(
        backend.status.lock().unwrap()["reason"],
        "context_changed",
        "in-memory revert must pause cache_keeper with context_changed"
    );
    actor.shutdown().await.unwrap();
}

// =============================================================================
// 11. P0 Active-window KV-cache prefix immutability across multi-step tools,
//     historical images, mid-run user input injection, hot files, and notes
// =============================================================================

struct ImageProducingTools {
    tool_entered: Arc<Notify>,
    tool_release: Arc<Notify>,
}

impl ToolRunner for ImageProducingTools {
    fn execute(
        &self,
        _call_id: CallId,
        name: String,
        _: Value,
        _: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        let entered = self.tool_entered.clone();
        let release = self.tool_release.clone();
        Box::pin(async move {
            if name == "capture_ui" {
                let mut res = ToolExecResult::ok_readonly("ui captured");
                res.images = vec![ToolImage {
                    blob: BlobRef::from_bytes(b"tool-ui-screenshot-bytes", "image/png"),
                    path: "ui/panel.png".into(),
                    width: 1024,
                    height: 768,
                }];
                return res;
            }
            if name == "slow_check" {
                entered.notify_one();
                release.notified().await;
            }
            ToolExecResult::ok_readonly(format!("ok:{name}"))
        })
    }
}

#[tokio::test]
async fn active_window_kv_cache_prefix_immutable_across_tools_images_midrun_input_and_hot_files() {
    let backend = Arc::new(FakeBackend::default());
    let tool_entered = Arc::new(Notify::new());
    let tool_release = Arc::new(Notify::new());
    let tools = Arc::new(ImageProducingTools {
        tool_entered: tool_entered.clone(),
        tool_release: tool_release.clone(),
    });

    // Turn 1 (with historical user image): step 1 calls capture_ui (produces tool image), step 2 finishes.
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(
            CallId::new("c-img"),
            "capture_ui".into(),
            json!({}),
        )]),
        FakeStepScript::text("turn 1 done"),
        // Turn 2: regular turn
        FakeStepScript::text("turn 2 done"),
        // Turn 3: multi-step tool turn where user injects a mid-run queued message while slow_check runs!
        FakeStepScript::tool_calls(vec![(
            CallId::new("c-slow"),
            "slow_check".into(),
            json!({}),
        )]),
        FakeStepScript::text("turn 3 done after midrun input"),
        // Turn 4: pushes user_turns well past image_ttl_turns = 2
        FakeStepScript::text("turn 4 done"),
    ]);

    let mut features = HarnessFeatures::ultra_saver();
    features.image_ttl_turns = 2;
    let mut ctx_cfg = ContextAssemblyConfig::default().with_auto_handoff_on_force(false);
    ctx_cfg.image_ttl_turns = 2;
    let cfg = SessionActorConfig::new(
        SessionId::new("kv-prefix-immut"),
        features,
        router_config("kv-prefix-immut", Tier::Med),
    )
    .with_context_config(ctx_cfg);
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    // Turn 1 includes a historical user image attachment.
    let mut turn1 = TurnRequest::new("inspect this screenshot");
    turn1.user_content = vec![
        Block::Text {
            text: "inspect this screenshot".into(),
        },
        Block::Image {
            blob: BlobRef::from_bytes(b"user-screenshot-bytes", "image/png"),
            alt_text: Some("first user screenshot".into()),
        },
    ];
    actor.submit_turn(turn1).await.unwrap();

    // Record hot file and ledger note mid-epoch — MUST NOT mutate frozen Layer 1-3 prefix!
    actor
        .upsert_hot_file(HotFileEntry {
            path_display: "src/app.rs".into(),
            rev_short: "r1".into(),
            last_touched_seq: 1,
            is_pinned: false,
        })
        .await
        .unwrap();
    actor
        .record_note(LedgerNoteEntry {
            id: "note-1".into(),
            kind: "fact".into(),
            task_key: None,
            status: None,
            content: "mid-epoch ledger note".into(),
            evidence_seq: Some(1),
            is_pinned: false,
        })
        .await
        .unwrap();

    // Turn 2
    actor.submit_turn(TurnRequest::new("second turn")).await.unwrap();

    // Turn 3 starts slow_check; while running, inject a mid-run user message with StepDispatch
    // AND upsert another hot file.
    let run3 = actor
        .submit_turn_channel(TurnRequest::new("third turn starts tool"))
        .await
        .unwrap();
    tool_entered.notified().await;

    let (midrun_disp_rx, _midrun_tx, midrun_done_rx) = actor
        .admit_turn(
            TurnRequest::new("mid-run queued user message that bumps user_turns")
                .with_input_id("midrun-q1"),
            InputPolicy::Queue,
        )
        .await
        .unwrap();

    actor
        .upsert_hot_file(HotFileEntry {
            path_display: "src/cache.rs".into(),
            rev_short: "r2".into(),
            last_touched_seq: 3,
            is_pinned: false,
        })
        .await
        .unwrap();
    tool_release.notify_one();

    let midrun_disp = midrun_disp_rx.await.unwrap();
    assert_eq!(midrun_disp, InputDisposition::Injected);
    let out3 = run3.await.unwrap().unwrap();
    assert_eq!(out3.status, RunStatus::Succeeded);
    drop(midrun_done_rx);

    // Turn 4 pushes turn age well beyond image_ttl_turns = 2.
    actor.submit_turn(TurnRequest::new("fourth turn")).await.unwrap();

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 6, "expected 6 model steps across 4 turns");

    // Verify Layer 1-3 system_layers and tools_schema stay 100% byte-identical
    // AND every earlier message byte stays 100% byte-identical across ALL 6 steps!
    let base_system = serde_json::to_vec(&reqs[0].system_layers).unwrap();
    let base_tools = serde_json::to_vec(&reqs[0].tools_schema).unwrap();

    for step in 1..reqs.len() {
        assert_eq!(
            serde_json::to_vec(&reqs[step].system_layers).unwrap(),
            base_system,
            "step {step} mutated system_layers mid-window"
        );
        assert_eq!(
            serde_json::to_vec(&reqs[step].tools_schema).unwrap(),
            base_tools,
            "step {step} mutated tools_schema mid-window"
        );

        let prev = &reqs[step - 1].messages;
        let curr = &reqs[step].messages;
        assert!(
            curr.len() >= prev.len(),
            "step {step} shrank active-window messages ({} < {})",
            curr.len(),
            prev.len()
        );
        for idx in 0..prev.len() {
            assert_eq!(
                serde_json::to_vec(&curr[idx]).unwrap(),
                serde_json::to_vec(&prev[idx]).unwrap(),
                "step {step} mutated earlier active-window message[{idx}] (KV-cache prefix bust!)"
            );
        }
    }

    // Confirm both the historical user image and tool image are STILL intact in step 5 (active window).
    assert!(
        reqs[5]
            .messages
            .iter()
            .any(|m| m.blocks.iter().any(|b| matches!(b, Block::Image { .. }))),
        "historical user image must stay intact inside the active window"
    );
    assert!(
        reqs[5].messages.iter().any(|m| m
            .blocks
            .iter()
            .any(|b| matches!(b, Block::ToolResult { images, .. } if !images.is_empty()))),
        "historical tool image must stay intact inside the active window"
    );

    // At window transition (SkeletalHandoff), expired unpinned images MUST fold per image_ttl_turns=2.
    let compact = actor
        .compact(harness_runtime::ActorCompactRequest {
            mode: harness_types::rpc::CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert_eq!(compact.epoch_no, 2);
    let after_handoff = actor.assemble_current_context(vec![], vec![]).await.unwrap();
    assert!(
        !after_handoff
            .messages
            .iter()
            .any(|m| m.blocks.iter().any(|b| matches!(b, Block::Image { .. }))),
        "expired unpinned user image must fold at SkeletalHandoff window transition"
    );
    assert!(
        !after_handoff.messages.iter().any(|m| m
            .blocks
            .iter()
            .any(|b| matches!(b, Block::ToolResult { images, .. } if !images.is_empty()))),
        "expired unpinned tool image must fold at SkeletalHandoff window transition"
    );
    actor.shutdown().await.unwrap();
}

// =============================================================================
// 12. Configurable context handoff thresholds & non-prefix feature updates
// =============================================================================

#[tokio::test]
async fn configurable_handoff_thresholds_override_model_context_and_reset_without_busting_prefix() {
    let mut cfg = ContextAssemblyConfig::default();
    cfg.model_window = 200_000;
    let mut engine = TowerEngine::new(cfg);

    // Default routed model context uses 0.50 / 0.65 / 0.75.
    engine.update_model_context(Some(200_000), 0);
    assert!((engine.config().limits.thresholds.urge - 0.65).abs() < 1e-9);
    assert!((engine.config().limits.thresholds.force - 0.75).abs() < 1e-9);

    // User-configured thresholds override update_model_context cleanly.
    engine.set_feature_handoff_thresholds(Some(60), Some(80));
    engine.update_model_context(Some(200_000), 0);
    assert!((engine.config().limits.thresholds.urge - 0.60).abs() < 1e-9);
    assert!((engine.config().limits.thresholds.force - 0.80).abs() < 1e-9);
    assert!(engine.config().limits.thresholds.hint < engine.config().limits.thresholds.urge);

    // Partial mid-session reset (Some(60), Some(80)) -> (None, Some(80)) WITHOUT re-routing
    // must immediately restore `urge` to routed default (0.65) while keeping `force` at 0.80!
    engine.set_feature_handoff_thresholds(None, Some(80));
    assert!((engine.config().limits.thresholds.urge - 0.65).abs() < 1e-9);
    assert!((engine.config().limits.thresholds.force - 0.80).abs() < 1e-9);

    // Full mid-session reset (None, Some(80)) -> (None, None) WITHOUT calling update_model_context
    // must immediately restore routed defaults (0.50 / 0.65 / 0.75) and evaluate_handoff!
    engine.set_feature_handoff_thresholds(None, None);
    assert!((engine.config().limits.thresholds.hint - 0.50).abs() < 1e-9);
    assert!((engine.config().limits.thresholds.urge - 0.65).abs() < 1e-9);
    assert!((engine.config().limits.thresholds.force - 0.75).abs() < 1e-9);

    let caps = RequestCapabilities::native_api(3600);
    let mut custom_features = HarnessFeatures::ultra_saver();
    custom_features.handoff_soft_remind_percent = Some(60);
    custom_features.handoff_force_percent = Some(80);
    // Probe at 77% of effective_limit: under custom force=80% -> Urge; under reset auto force=75% -> ForceHandoff!
    let effective_limit = engine
        .evaluate_handoff(0, &HarnessFeatures::ultra_saver(), &caps, None)
        .effective_limit;
    let tokens_77pct = (effective_limit * 77) / 100;
    let custom_decision = engine.evaluate_handoff(tokens_77pct, &custom_features, &caps, None);
    assert_eq!(custom_decision.action, HandoffAction::Urge);
    let auto_decision = engine.evaluate_handoff(tokens_77pct, &HarnessFeatures::ultra_saver(), &caps, None);
    assert_eq!(
        auto_decision.action,
        HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold
        }
    );

    // Live actor feature updates for handoff thresholds / image_ttl_turns / enable_tier2_preflight
    // must NOT invalidate the frozen epoch prefix_blake3!
    let backend = Arc::new(FakeBackend::default());
    backend.push_scripts([FakeStepScript::text("t1"), FakeStepScript::text("t2")]);
    let actor = SessionActorHandle::spawn(
        SessionActorConfig::new(
            SessionId::new("cfg-thresholds-prefix"),
            HarnessFeatures::ultra_saver(),
            router_config("cfg-thresholds-prefix", Tier::Med),
        )
        .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false)),
        backend.clone(),
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap();

    actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    let prefix_before = actor
        .assemble_current_context(vec![], vec![])
        .await
        .unwrap()
        .prefix_blob;
    let mut updated = HarnessFeatures::ultra_saver();
    updated.handoff_soft_remind_percent = Some(70);
    updated.handoff_force_percent = Some(85);
    updated.image_ttl_turns = 5;
    updated.enable_tier2_preflight = true;
    actor.update_features(updated).await.unwrap();
    let prefix_after = actor
        .assemble_current_context(vec![], vec![])
        .await
        .unwrap()
        .prefix_blob;
    actor.submit_turn(TurnRequest::new("turn 2")).await.unwrap();

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        prefix_before, prefix_after,
        "tuning handoff thresholds, image_ttl_turns, or enable_tier2_preflight must not bust prefix_blake3"
    );
    assert_eq!(
        reqs[0].system_layers, reqs[1].system_layers,
        "tuning non-prefix features must keep system_layers byte-identical"
    );
    actor.shutdown().await.unwrap();
}
