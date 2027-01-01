//! When a session moves to a new window.

use std::fs;
use std::sync::Arc;

use harness_context::{estimate_tokens, HandoffAction, HandoffReason, LedgerNoteEntry};
use harness_runtime::actor::{BoxFuture, ModelStream};
use harness_runtime::{
    ActorCompactRequest, ContextAssemblyConfig, ManualClock, RuntimeBackend, SessionActorConfig, SessionActorHandle,
    ToolExecResult, TowerEngine, TurnRequest,
};
use harness_types::events::{PinTargetKind, RunStatus};
use harness_types::features::{ContextLimits, ContextThresholds};
use harness_types::message::Block;
use harness_types::rpc::CompactMode;
use harness_types::{
    CallId, ChannelKind, HarnessFeatures, ModelEvent, PreparedRequest, ProviderError, ProviderId, RequestCapabilities,
    SessionId, TokenUsage, WorkspaceId,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::scripted::{RecordingBackend, ScriptedStep, ScriptedToolRunner};
use crate::support::{open_store_with_session, stored_config};

#[test]
fn tower_chapter_keeps_opening_and_final_conclusion() {
    use harness_types::message::Provenance;
    use harness_types::{Block, Message, MessageId, Role};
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
    let first = engine.assemble_request(&features, &caps, &[], &[], true);
    let tools = [json!({"name":"new_tool","input_schema":{"type":"object"}})];
    let skills = ["new_skill".to_owned()];
    let second = engine.assemble_request_with_mcp(&features, &caps, &[], &[], false, &tools, &skills);
    // Standing layers are locked within an epoch; the live tool catalog is not.
    assert_eq!(first.system_layers, second.system_layers);
    assert_ne!(first.tools_schema, second.tools_schema);
    engine.state_mut().epoch_no += 1;
    let next = engine.assemble_request_with_mcp(&features, &caps, &[], &[], false, &tools, &skills);
    assert_ne!(first.prefix_blob, next.prefix_blob);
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
        stored_config(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_context_config(ctx_cfg),
        Arc::clone(&backend),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();

    // Permanent pins: a file slice and a note.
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

    // Turn 2 (same epoch): the cached prefix must be the one Turn 1 sent.
    let t2 = handle.submit_turn(TurnRequest::new("Second question in same epoch")).await.unwrap();
    assert_eq!(t1.epoch_no, t2.epoch_no);
    assert!(t1.prefix_blake3.is_some());
    assert_eq!(t1.prefix_blake3, t2.prefix_blake3, "within an epoch, prefix_blake3 must remain byte-identical");
    let requests = backend.requests();
    assert_eq!(requests[0].system_layers, requests[1].system_layers);
    assert_eq!(requests[0].tools_schema, requests[1].tools_schema);
    assert!(
        estimate_tokens(&requests[1].system_layers[2]) <= 15_000,
        "Layer 3 skeletal tower must respect 15k ceiling"
    );

    // More new messages than tier 3 holds, so that the handoff writes a chapter card.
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

    // All three kinds of pins must be in tier 1 after the handoff.
    let handoff = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::SkeletalHandoff,
            target_checkpoint_id: None,
            explicit_squash_requested: false,
        })
        .await
        .unwrap();
    assert_eq!(handoff.epoch_no, 2);
    handle.submit_turn(TurnRequest::new("First question of the next epoch")).await.unwrap();
    let after_handoff = backend.requests().pop().unwrap();
    let layer3 = after_handoff.system_layers.get(2).expect("layer3 must exist");
    assert!(estimate_tokens(layer3) <= 15_000);
    assert!(layer3.contains("First question with locked epoch prefix"));
    assert!(layer3.contains("crates/runtime/src/rewind.rs:1-40"));
    assert!(layer3.contains("Always check external BLAKE3 before restore"));
    assert!(handoff.handoff_result.as_ref().unwrap().new_chapter_card.as_ref().map(|c| c.start_seq).unwrap_or(0) >= 1);

    handle.shutdown().await.unwrap();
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
    let cfg = stored_config(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true));
    let handle = SessionActorHandle::spawn(cfg, backend, tools).unwrap();

    let out = handle.submit_turn(TurnRequest::new("Check cached window")).await.unwrap();
    assert_eq!(
        out.handoff_decision.as_ref().map(|d| d.action),
        Some(HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold })
    );
    assert_eq!(out.epoch_no, 2);
    assert_eq!(handle.context_snapshot().await.unwrap().epoch_no, 2);
    let snapshot = handle.snapshot().await.unwrap();
    assert_eq!(snapshot.prefix_blake3, None, "no request of the new window exists yet");

    handle.shutdown().await.unwrap();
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
    let cfg = stored_config(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_context_config(test_context_config(100_000, ContextLimits::default()).with_auto_handoff_on_force(true))
        .with_clock(Arc::clone(&clock) as Arc<dyn harness_runtime::Clock>);
    let handle = SessionActorHandle::spawn(cfg, backend.clone(), tools).unwrap();

    let t1 = handle.submit_turn(TurnRequest::new("Turn 1")).await.unwrap();
    assert_eq!(t1.epoch_no, 1);
    assert_eq!(t1.handoff_decision.as_ref().map(|d| d.action), Some(HandoffAction::None));

    // Idle for longer than the cache lives: the next turn starts with a handoff.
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
        let cfg = stored_config(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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

struct ModelCacheTtlBackend(RecordingBackend);
impl RuntimeBackend for ModelCacheTtlBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }
    fn cache_ttl_for(&self, provider: &ProviderId, model: &str) -> Option<u64> {
        assert_eq!(provider.as_str(), "test-provider");
        assert_eq!(model, "claude-sonnet-4");
        Some(1800)
    }
    fn context_window_for(&self, _: &ProviderId, _: &str) -> Option<u64> {
        Some(128_000)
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
async fn model_cache_ttl_overrides_adapter_default_before_handoff() {
    for (idle_ms, input_tokens, expected_epoch, expired) in [
        (422_000, 41_863, 1, false),
        (1_080_000, 41_251, 1, false),
        (1_800_000, 41_251, 1, false),
        (1_801_000, 41_251, 2, true),
        (1_801_000, 31_999, 1, false),
    ] {
        let clock = Arc::new(ManualClock::new(1_000_000));
        let sid = SessionId::new("model-cache-ttl");
        let backend = Arc::new(ModelCacheTtlBackend(RecordingBackend::new(
            RequestCapabilities::native_api(300),
            vec![ScriptedStep {
                events: vec![
                    ModelEvent::TextDelta { text: "Cached reply".into() },
                    ModelEvent::Usage { usage: TokenUsage { input_tokens, ..Default::default() } },
                    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None },
                ],
            }],
        )));
        let cfg = stored_config(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
            .with_context_config(
                test_context_config(128_000, ContextLimits::default()).with_auto_handoff_on_force(true),
            )
            .with_clock(clock.clone());
        let handle =
            SessionActorHandle::spawn(cfg, backend.clone(), Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
        let first = handle.submit_turn(TurnRequest::new("Before idle")).await.unwrap();
        assert_eq!(first.epoch_no, 1);
        assert_eq!(first.handoff_decision.unwrap().effective_limit, 128_000);
        clock.advance_ms(idle_ms);
        let next = handle.submit_turn(TurnRequest::new("After idle")).await.unwrap();
        assert_eq!(next.epoch_no, expected_epoch, "idle {idle_ms}, input {input_tokens}");
        assert_eq!(
            next.handoff_decision.unwrap().action,
            if expired {
                HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired }
            } else {
                HandoffAction::None
            }
        );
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

struct ChannelBackend(RecordingBackend, ChannelKind);
impl RuntimeBackend for ChannelBackend {
    fn capabilities(&self) -> RequestCapabilities {
        self.0.capabilities()
    }
    fn channel(&self, _: &SessionId, _: &ProviderId) -> Option<ChannelKind> {
        Some(self.1)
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
    let backend = Arc::new(ChannelBackend(inner, ChannelKind::ChatGpt));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("chatgpt-midturn");
    let wid = WorkspaceId::new("chatgpt-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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

async fn midturn_epoch_for(channel: ChannelKind) -> u64 {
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
    let backend = Arc::new(ChannelBackend(inner, channel));
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("gate-midturn");
    let wid = WorkspaceId::new("gate-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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
async fn agy_switches_its_window_inside_a_turn_only_over_the_gateway() {
    assert_eq!(midturn_epoch_for(ChannelKind::AgyGateway).await, 2);
    assert_eq!(midturn_epoch_for(ChannelKind::AgyCli).await, 1);
}

// Forced turn-start handoff records its trigger.
#[tokio::test]
async fn forced_turn_start_handoff_records_trigger_on_context_activated() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("trigger-rec");
    let wid = WorkspaceId::new("trigger-rec-ws");
    let store = open_store_with_session(tmp.path(), &root, &sid, &wid);
    let backend = Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![]));
    let cfg = SessionActorConfig::new(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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
    for (channel, expected) in
        [(ChannelKind::ChatGpt, RoutingMode::InPlace), (ChannelKind::Responses, RoutingMode::ShadowConsultAndInject)]
    {
        let backend =
            Arc::new(ChannelBackend(RecordingBackend::new(RequestCapabilities::native_api(100_000), vec![]), channel));
        let sid = SessionId::new("subscription-effort");
        let cfg = stored_config(sid.clone(), HarnessFeatures::default(), one_provider_router(&sid))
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
        assert_eq!(out.override_outcomes[0].routing_mode, expected, "{channel:?}");
        if expected == RoutingMode::InPlace {
            let requests = backend.0.requests();
            assert_eq!(requests.len(), 1, "no side request");
            assert_eq!(requests[0].thinking, ThinkingLevel::Low);
        }
        handle.shutdown().await.unwrap();
    }
}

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
    assert_eq!(d_force.action, HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold });

    // Custom ContextLimits (limit_tokens & thresholds) must be respected even when window is Some.
    let custom_limits = ContextLimits {
        limit_tokens: 120_000,
        thresholds: ContextThresholds { hint: 0.40, urge: 0.70, force: 0.85 },
        ..ContextLimits::default()
    };
    let mut custom_engine = TowerEngine::new(ContextAssemblyConfig::default().with_limits(custom_limits));
    custom_engine.update_model_context(Some(500_000), 0);
    let custom_decision = custom_engine.evaluate_handoff(105_000, &features, &caps, None);
    assert_eq!(custom_decision.effective_limit, 120_000);
    assert_eq!(custom_decision.action, HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold });
}
