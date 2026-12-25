//! How large the window is taken to be before and after a request.

use std::fs;
use std::sync::Arc;

use harness_context::{estimate_tokens, HandoffAction, HandoffReason};
use harness_runtime::{
    reconstruct_session_context_from_events, ManualClock, SessionActorConfig, SessionActorHandle, TurnRequest,
    WindowUsageSource,
};
use harness_types::features::ContextLimits;
use harness_types::message::Block;
use harness_types::{HarnessFeatures, ModelEvent, RequestCapabilities, SessionId, TokenUsage, WorkspaceId};
use serde_json::json;
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::open_store_with_session;
use crate::support::scripted::{RecordingBackend, ScriptedStep, ScriptedToolRunner};

#[tokio::test]
async fn prepared_input_estimate_counts_fork_prefix_and_extra_layers_but_real_usage_wins() {
    for actual in [None, Some(1_200)] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let sid = SessionId::new("fork-envelope");
        let wid = WorkspaceId::new("ws-envelope");
        let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
        let tools = json!({"mode":"classic_tools","tools":[{"name":"read","description":"Read a file."}]});
        let inherited = vec!["甲".repeat(9_000), "project".into(), "prior context".into()];
        let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);
    let clock = Arc::new(ManualClock::new(1_000_000));

    // Turn 1 reports 30_000 input tokens, above the 25 % at which an expired cache means a handoff.
    let backend1 = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(300),
        vec![ScriptedStep {
            events: vec![
                ModelEvent::TextDelta { text: "Turn 1 cached response".to_string() },
                ModelEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: 10_000,
                        output_tokens: 9_000, // output does not count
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
    let cfg1 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id.clone(), ws_root.clone())
            .with_context_config(
                test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true),
            )
            .with_clock(Arc::clone(&clock) as Arc<dyn harness_runtime::Clock>);
    let h1 = SessionActorHandle::spawn(cfg1, backend1, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    let t1 = h1.submit_turn(TurnRequest::new("Turn 1")).await.unwrap();
    assert_eq!(t1.epoch_no, 1);
    let snap1 = h1.context_snapshot().await.unwrap();
    assert_eq!(snap1.window_usage_source, WindowUsageSource::ReportedCanonical);
    assert_eq!(snap1.effective_window_tokens, 30_000);
    h1.shutdown().await.unwrap();

    // A restart without an estimate: the reported usage comes from the events.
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
    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(
                test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true),
            )
            .with_reconstructed_context(reconstructed)
            .with_clock(Arc::clone(&clock) as Arc<dyn harness_runtime::Clock>);
    let h2 = SessionActorHandle::spawn(cfg2, backend2.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let snap_restarted = h2.context_snapshot().await.unwrap();
    assert_eq!(snap_restarted.window_usage_source, WindowUsageSource::ReportedCanonical);
    assert_eq!(snap_restarted.effective_window_tokens, 30_000);

    // The cache has expired, so the next turn starts with a handoff.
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
    // Turn 2 reported no usage: the number is an estimate again.
    assert_eq!(snap2.window_usage_source, WindowUsageSource::LocalEstimated);

    h2.shutdown().await.unwrap();
}
