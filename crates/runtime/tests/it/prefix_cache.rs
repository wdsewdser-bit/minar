//! The bytes in front of the newest message stay the same within an epoch.

use std::sync::Arc;

use harness_context::{HandoffAction, HandoffReason, HotFileEntry, LedgerNoteEntry};
use harness_runtime::actor::BoxFuture;
use harness_runtime::{
    ContextAssemblyConfig, InputDisposition, InputPolicy, SessionActorConfig, SessionActorHandle, ToolExecResult,
    ToolRunner, TowerEngine, TurnRequest,
};
use harness_types::events::{PinTargetKind, RunStatus};
use harness_types::message::Block;
use harness_types::rpc::CompactMode;
use harness_types::{
    BlobRef, CallId, HarnessFeatures, Message, RequestCapabilities, SessionId, Tier, ToolImage, WorkspaceId,
};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::shared_opus_router;
use crate::support::{open_store_with_session, stored_config};

#[tokio::test]
async fn epoch_prefix_invalidates_on_update_features_pin_and_layer3_rebuild() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let sid = SessionId::new("sess-prefix-inv");
    let wid = WorkspaceId::new("ws-prefix-inv");
    let store = open_store_with_session(tmp.path(), &ws, &sid, &wid);

    let mut features = HarnessFeatures::default();
    features.enable_inline_notes = true;
    let backend = Arc::new(FakeBackend::new(RequestCapabilities::native_api(300)));
    backend.push_scripts([FakeStepScript::text("step 1"), FakeStepScript::text("step 2")]);
    let cfg = SessionActorConfig::new(sid, features.clone(), shared_opus_router("sess-prefix-inv", Tier::Med))
        .with_store(store.clone())
        .with_workspace(wid, ws)
        .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false));
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();

    // The first request fills epoch_prefix with [INLINE_NOTES_SPEC].
    let before = actor.submit_turn(TurnRequest::new("hello store")).await.unwrap();
    assert!(backend.recorded_requests()[0].system_layers[0].contains("[INLINE_NOTES_SPEC]"));

    // (a) UpdateFeatures toggles enable_inline_notes -> epoch_prefix MUST invalidate immediately!
    let mut updated = features.clone();
    updated.enable_inline_notes = false;
    actor.update_features(updated.clone()).await.unwrap();
    let after = actor.submit_turn(TurnRequest::new("hello again")).await.unwrap();
    assert!(
        !backend.recorded_requests()[1].system_layers[0].contains("[INLINE_NOTES_SPEC]"),
        "UpdateFeatures must invalidate cached epoch_prefix"
    );
    assert!(before.prefix_blake3.is_some());
    assert_ne!(before.prefix_blake3, after.prefix_blake3);

    // (b) toggle_pin when Layer 3 was not yet sealed (even if epoch_prefix was already cached)
    //     invalidates epoch_prefix and surfaces the newly pinned FileSlice in Layer 3!
    let mut pin_engine = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::native_api(300);
    let mut no_handoff = features.clone();
    no_handoff.enable_skeletal_handoff = false;
    let p1 = pin_engine.assemble_request(&no_handoff, &caps, &[], &[], true);
    assert_eq!(p1.system_layers.len(), 2);
    let mut dummy_msgs = Vec::new();
    assert!(pin_engine.toggle_pin(&features, &mut dummy_msgs, PinTargetKind::FileSlice, "src/lib.rs", true));
    let p2 = pin_engine.assemble_request(&features, &caps, &[], &[], false);
    assert!(
        p2.system_layers.len() >= 3 && p2.system_layers[2].contains("src/lib.rs"),
        "toggle_pin must invalidate cached epoch_prefix when Layer 3 is built: {:?}",
        p2.system_layers
    );
    assert_ne!(p1.prefix_blob.blake3, p2.prefix_blob.blake3);

    // On an actor whose epoch-1 Layer 3 is already sealed, toggle_pin records the pin
    // (and preserves intra-epoch Layer 3 stability until next handoff).
    actor.toggle_pin(PinTargetKind::FileSlice, "src/lib.rs", true).await.unwrap();
    let snap_after_pin = actor.context_snapshot().await.unwrap();
    assert!(snap_after_pin.tower_state.pinned_items.iter().any(|p| p.kind == "file_slice" && p.id == "src/lib.rs"));

    // (c) Direct TowerEngine::rebuild_sealed_layer3 invalidates epoch_prefix.
    let mut direct = TowerEngine::new(ContextAssemblyConfig::default());
    let caps = RequestCapabilities::native_api(300);
    let d1 = direct.assemble_request(&features, &caps, &[], &[], true);
    direct.upsert_note(LedgerNoteEntry {
        id: "n-1".into(),
        kind: "decision".into(),
        task_key: Some("k".into()),
        status: Some("active".into()),
        content: "DIRECT_REBUILD_MARKER".into(),
        evidence_seq: None,
        is_pinned: true,
    });
    direct.rebuild_sealed_layer3(&features, &[]);
    let d2 = direct.assemble_request(&features, &caps, &[], &[], false);
    assert!(
        d2.system_layers.get(2).is_some_and(|l3| l3.contains("DIRECT_REBUILD_MARKER")),
        "rebuild_sealed_layer3 must invalidate cached epoch_prefix"
    );
    assert_ne!(d1.prefix_blob.blake3, d2.prefix_blob.blake3);

    actor.shutdown().await.unwrap();
}

struct ImageProducingTools {
    tool_entered: Arc<Notify>,
    tool_release: Arc<Notify>,
}

fn touched(path: &str, rev: &str) -> HotFileEntry {
    HotFileEntry { path_display: path.into(), rev_short: rev.into(), last_touched_seq: 0, is_pinned: false }
}

impl ToolRunner for ImageProducingTools {
    fn execute(&self, _call_id: CallId, name: String, _: Value, _: CancellationToken) -> BoxFuture<ToolExecResult> {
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
                    drawn: None,
                }];
                return res.with_hot_files(vec![touched("src/app.rs", "r1")]);
            }
            if name == "slow_check" {
                entered.notify_one();
                release.notified().await;
                return ToolExecResult::ok_readonly("ok:slow_check")
                    .with_hot_files(vec![touched("src/cache.rs", "r2")]);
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
    let tools =
        Arc::new(ImageProducingTools { tool_entered: tool_entered.clone(), tool_release: tool_release.clone() });

    // Turn 1 (with historical user image): step 1 calls capture_ui (produces tool image), step 2 finishes.
    backend.push_scripts([
        FakeStepScript::tool_calls(vec![(CallId::new("c-img"), "capture_ui".into(), json!({}))]),
        FakeStepScript::text("turn 1 done"),
        // Turn 2: regular turn
        FakeStepScript::text("turn 2 done"),
        // Turn 3: multi-step tool turn where user injects a mid-run queued message while slow_check runs!
        FakeStepScript::tool_calls(vec![(CallId::new("c-slow"), "slow_check".into(), json!({}))]),
        FakeStepScript::text("turn 3 done after midrun input"),
        // Turn 4: pushes user_turns well past image_ttl_turns = 2
        FakeStepScript::text("turn 4 done"),
        FakeStepScript::text("first turn of the next window"),
    ]);

    let mut features = HarnessFeatures::ultra_saver();
    features.image_ttl_turns = 2;
    let mut ctx_cfg = ContextAssemblyConfig::default().with_auto_handoff_on_force(false);
    ctx_cfg.image_ttl_turns = 2;
    let cfg =
        stored_config(SessionId::new("kv-prefix-immut"), features, shared_opus_router("kv-prefix-immut", Tier::Med))
            .with_context_config(ctx_cfg);
    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    // Turn 1 includes a historical user image attachment.
    let mut turn1 = TurnRequest::new("inspect this screenshot");
    turn1.user_content = vec![
        Block::Text { text: "inspect this screenshot".into() },
        Block::Image {
            blob: BlobRef::from_bytes(b"user-screenshot-bytes", "image/png"),
            alt_text: Some("first user screenshot".into()),
        },
    ];
    actor.submit_turn(turn1).await.unwrap();

    // The tool of turn 1 touched a hot file. That and a ledger note mid-epoch MUST NOT mutate the
    // frozen Layer 1-3 prefix!
    actor
        .record_note(LedgerNoteEntry {
            id: "note-1".into(),
            kind: "decision".into(),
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

    // Turn 3 starts slow_check, which touches another hot file; while it runs, inject a mid-run user
    // message with StepDispatch.
    let run3 = actor.submit_turn_channel(TurnRequest::new("third turn starts tool")).await.unwrap();
    tool_entered.notified().await;

    let (midrun_disp_rx, _midrun_tx, midrun_done_rx) = actor
        .admit_turn(
            TurnRequest::new("mid-run queued user message that bumps user_turns").with_input_id("midrun-q1"),
            InputPolicy::Queue,
        )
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
    assert_eq!(actor.context_snapshot().await.unwrap().tower_state.hot_files.len(), 2);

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
            // The store numbers a message when its turn is committed; no adapter sends that number.
            let sent = |message: &Message| serde_json::to_vec(&Message { seq: 0, ..message.clone() }).unwrap();
            assert_eq!(
                sent(&curr[idx]),
                sent(&prev[idx]),
                "step {step} mutated earlier active-window message[{idx}] (KV-cache prefix bust!)"
            );
        }
    }

    // Confirm both the historical user image and tool image are STILL intact in step 5 (active window).
    assert!(
        reqs[5].messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::Image { .. }))),
        "historical user image must stay intact inside the active window"
    );
    assert!(
        reqs[5]
            .messages
            .iter()
            .any(|m| m.blocks.iter().any(|b| matches!(b, Block::ToolResult { images, .. } if !images.is_empty()))),
        "historical tool image must stay intact inside the active window"
    );

    // At window transition (SkeletalHandoff), expired unpinned images MUST fold per image_ttl_turns=2.
    let compact = actor
        .compact(harness_runtime::ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert_eq!(compact.epoch_no, 2);
    actor.submit_turn(TurnRequest::new("fifth turn")).await.unwrap();
    let after_handoff = backend.recorded_requests().pop().unwrap();
    assert!(
        !after_handoff.messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::Image { .. }))),
        "expired unpinned user image must fold at SkeletalHandoff window transition"
    );
    assert!(
        !after_handoff
            .messages
            .iter()
            .any(|m| m.blocks.iter().any(|b| matches!(b, Block::ToolResult { images, .. } if !images.is_empty()))),
        "expired unpinned tool image must fold at SkeletalHandoff window transition"
    );
    actor.shutdown().await.unwrap();
}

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
    let effective_limit = engine.evaluate_handoff(0, &HarnessFeatures::ultra_saver(), &caps, None).effective_limit;
    let tokens_77pct = (effective_limit * 77) / 100;
    let custom_decision = engine.evaluate_handoff(tokens_77pct, &custom_features, &caps, None);
    assert_eq!(custom_decision.action, HandoffAction::Urge);
    let auto_decision = engine.evaluate_handoff(tokens_77pct, &HarnessFeatures::ultra_saver(), &caps, None);
    assert_eq!(auto_decision.action, HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold });

    // Live actor feature updates for handoff thresholds / image_ttl_turns / enable_tier2_preflight
    // must NOT invalidate the frozen epoch prefix_blake3!
    let backend = Arc::new(FakeBackend::default());
    backend.push_scripts([FakeStepScript::text("t1"), FakeStepScript::text("t2")]);
    let actor = SessionActorHandle::spawn(
        stored_config(
            SessionId::new("cfg-thresholds-prefix"),
            HarnessFeatures::ultra_saver(),
            shared_opus_router("cfg-thresholds-prefix", Tier::Med),
        )
        .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(false)),
        backend.clone(),
        Arc::new(FakeToolRunner::new()),
    )
    .unwrap();

    let before = actor.submit_turn(TurnRequest::new("turn 1")).await.unwrap();
    let mut updated = HarnessFeatures::ultra_saver();
    updated.handoff_soft_remind_percent = Some(70);
    updated.handoff_force_percent = Some(85);
    updated.image_ttl_turns = 5;
    updated.enable_tier2_preflight = true;
    actor.update_features(updated).await.unwrap();
    let after = actor.submit_turn(TurnRequest::new("turn 2")).await.unwrap();

    let reqs = backend.recorded_requests();
    assert_eq!(reqs.len(), 2);
    assert!(before.prefix_blake3.is_some());
    assert_eq!(
        before.prefix_blake3, after.prefix_blake3,
        "tuning handoff thresholds, image_ttl_turns, or enable_tier2_preflight must not bust prefix_blake3"
    );
    assert_eq!(
        reqs[0].system_layers, reqs[1].system_layers,
        "tuning non-prefix features must keep system_layers byte-identical"
    );
    actor.shutdown().await.unwrap();
}
