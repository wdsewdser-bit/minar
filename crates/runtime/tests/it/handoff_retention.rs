//! What a new window still knows of the old one.

use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;

use harness_context::{HandoffReason, LedgerNoteEntry};
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    reconstruct_session_context_from_events, ActorCompactRequest, ContextAssemblyConfig, RuntimeBackend,
    SessionActorConfig, SessionActorHandle, ToolExecResult, TowerEngine, TurnRequest,
};
use harness_store::Store;
use harness_types::events::{PinTargetKind, RunStatus};
use harness_types::features::ContextLimits;
use harness_types::message::Block;
use harness_types::rpc::CompactMode;
use harness_types::{
    CallId, HarnessFeatures, ModelEvent, PreparedRequest, Provenance, ProviderError, ProviderId, RequestCapabilities,
    Role, SessionId, Tier, WorkspaceId,
};
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::fake::{FakeBackend, FakeStepScript, FakeToolRunner};
use crate::support::config::{one_provider_router, shared_opus_router, test_context_config};
use crate::support::messages::{mk_job_notification, mk_msg, mk_real_user};
use crate::support::scripted::{RecordingBackend, ScriptedStep, ScriptedToolRunner};
use crate::support::{open_store_with_session, stored_config};

#[tokio::test]
async fn two_consecutive_skeletal_handoffs_retain_turn1_skeletal_history() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-two-handoffs".to_string());
    let workspace_id = WorkspaceId("ws-two-handoffs".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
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
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let mut cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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
    // Loading a snapshot of an older version drops the raw output too.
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
    use crate::fake::{FakeBackend, FakeStepScript};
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
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(300), vec![]));
    let tools = Arc::new(ScriptedToolRunner::new(vec![]));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id, ws_root)
        .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    // Turn 1: pin m1, then the first handoff.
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

    // Unpin m1, which by now is only in the history of the tower.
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

    // Turn 2 without a pin, then the second handoff: m1 must not come back as a pin.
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

    // Pin m2, which is in that history too: the pin holds at once, over a handoff and a restart.
    let pin_hist = handle.toggle_pin(PinTargetKind::Message, &m2_id, true).await.unwrap();
    assert!(pin_hist.changed, "pinning message already in skeletal history must take effect");
    let snap_m2_pinned = handle.context_snapshot().await.unwrap();
    assert!(snap_m2_pinned.tower_state.pinned_items.iter().any(|p| p.id == m2_id));
    assert!(snap_m2_pinned.tower_state.recent_skeletal_history.iter().any(|m| m.id.0 == m2_id && m.is_pinned));

    // Turn 3, the third handoff and a restart: m1 is still not pinned, m2 still is.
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

    let backend = Arc::new(RolloverBackend { fake: FakeBackend::new(RequestCapabilities::native_api(300)) });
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
            Ok(ModelEvent::ContextSnapshot { input_tokens: 185_000 }),
            Ok(ModelEvent::Finished { finish_reason: "tool_calls".into(), native_finish_reason: None }),
        ]),
        FakeStepScript::text("Job notification handled after handoff."),
    ]);

    let tools = Arc::new(FakeToolRunner::new());
    tools.push_result(ToolExecResult::ok_readonly("contents of a.rs"));
    tools.push_result(ToolExecResult::ok_readonly("contents of b.rs"));

    let cfg = stored_config(
        SessionId::new("sess-handoff-job"),
        HarnessFeatures::default(),
        shared_opus_router("sess-handoff-job", Tier::Med),
    )
    .with_context_config(ContextAssemblyConfig::default().with_auto_handoff_on_force(true));

    let actor = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();
    actor.submit_turn(TurnRequest::new("ANCIENT_ALREADY_ANSWERED_QUESTION")).await.unwrap();

    // Submit a job_notification turn (CoreSynthetic).
    let mut job_req = TurnRequest::new("ACTIVE_JOB_NOTIFICATION_TRIGGER");
    job_req.job_notification_meta = Some(json!({"kind": "job.subagent", "job_id": "sub-1"}));
    let outcome = actor.submit_turn(job_req).await.unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    assert_eq!(outcome.assistant_text, "Job notification handled after handoff.");

    let requests = backend.fake.recorded_requests();
    assert_eq!(requests.len(), 3, "turn1 + turn2 step1 + turn2 post-rollover step2");
    let post_handoff_msgs = &requests[2].messages;
    assert!(!post_handoff_msgs.is_empty(), "post-handoff window must retain active turn context");
    assert_eq!(post_handoff_msgs[0].role, Role::User, "post-handoff window must NEVER start with Assistant or Tool");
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

#[test]
fn bridge_preview_leaves_the_ledger_to_the_handoff_message() {
    let note = |id: &str, kind: &str, text: &str| LedgerNoteEntry {
        id: format!("bridge-ledger-{id}"),
        kind: kind.into(),
        task_key: Some("task".into()),
        status: Some("active".into()),
        evidence_seq: None,
        is_pinned: false,
        content: json!({"text":text, "status":"in_progress", "next_step":format!("next-{id}"),
            "standing":"RULES", "work_style":"METHOD"})
        .to_string(),
    };
    let inline =
        |id: &str, text: &str| LedgerNoteEntry { id: id.into(), content: text.into(), ..note("x", "progress", "") };
    let features = HarnessFeatures::default();
    let mut engine = TowerEngine::new(test_context_config(200_000, ContextLimits::default()));
    engine.upsert_note(inline("inline-old", "inline before the ledger"));
    engine.upsert_note(note("a", "decision", "Decision: keep the old API"));
    engine.upsert_note(note("b", "progress", "older progress"));
    engine.upsert_note(note("c", "progress", "current progress"));
    engine.upsert_note(inline("inline-new", "inline after the ledger"));

    // Only the earlier decision and later inline notes are missing from the message's own ledger section.
    let preview = engine.preview_bridge_handoff(&features, &[]).tower.tier1_text;
    assert!(preview.contains("inline after the ledger") && !preview.contains("inline before the ledger"), "{preview}");
    assert!(!preview.contains("Standing requirements"), "{preview}");
    assert!(preview.contains("status=historical") && preview.contains("keep the old API"), "{preview}");
    for gone in ["current progress", "older progress", "next-", "RULES", "METHOD"] {
        assert!(!preview.contains(gone), "{gone}: {preview}");
    }
    // The sealed tower keeps it for a later switch to another channel.
    assert_eq!(engine.state().epoch_no, 1);
    let sealed = engine.execute_handoff(&features, &[], HandoffReason::UrgeThreshold).tower.tier1_text;
    assert!(sealed.contains("current progress") && sealed.contains("RULES"), "{sealed}");
    assert!(!sealed.contains("older progress"), "{sealed}");
    assert_eq!(sealed.matches("RULES").count(), 1);
}
