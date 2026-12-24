//! A context that fills up changes neither a request nor the log before its limit is reached.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_watermarks_do_not_prompt_or_emit_advice_before_or_after_restart() {
    use harness_types::TokenUsage;
    let f = Fixture::new();
    f.service
        .provider_set_context_window(&f.admin, json!({"provider_id":"test","context_window":216_000}))
        .await
        .unwrap();
    let sid = f.create();
    // Cross both soft watermarks, including repeated measurements.
    for (i, tokens) in [90_000, 90_000, 130_000, 130_000].into_iter().enumerate() {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "checkpoint".into() },
            ModelEvent::Usage { usage: TokenUsage { input_tokens: tokens, ..Default::default() } },
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("advice-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let advice = f.events(&sid, "context.handoff_advised");
        assert!(advice.is_empty());
    }
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    for pair in requests.windows(2) {
        assert_soft_watermarks_leave_request_unchanged(&pair[0], &pair[1]);
    }
    let epoch_id =
        reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap().tower_state.epoch_id;
    append_internal_event(&f.service.dispatcher, &sid, "context.handoff_advised", None,
        json!({"epoch_id":epoch_id,"level":"urge","current_usage_tokens":130_000,"effective_limit":180_000,"message":"Legacy advice must never reach the model"}), None, auth::now_ms()).unwrap();
    let restart = f.restart();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "after restart".into() },
        ModelEvent::Usage { usage: TokenUsage { input_tokens: 130_000, ..Default::default() } },
    ]);
    restart
        .turn_send(
            &f.admin,
            command(
                "advice-restart",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "context.handoff_advised").len(), 1, "only the seeded legacy event remains");
    let requests = f.model.requests.lock().unwrap();
    assert_soft_watermarks_leave_request_unchanged(&requests[3], &requests[4]);
    assert!(!serde_json::to_string(&requests[4]).unwrap().contains("Legacy advice must never reach the model"));
}

// 核对提供商 prepare 实收请求，而不是仅检查组装器内部状态。
// Check requests actually received by provider.prepare, not just assembler state.
fn assert_soft_watermarks_leave_request_unchanged(previous: &PreparedRequest, current: &PreparedRequest) {
    assert_eq!(previous.system_layers, current.system_layers);
    assert_eq!(previous.tools_schema, current.tools_schema);
    let message_bytes = |messages: &[Message]| {
        serde_json::to_vec(
            &messages
                .iter()
                .map(|m| json!({"role":m.role,"blocks":m.blocks,"native_items":m.native_items}))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert_eq!(message_bytes(&previous.messages), message_bytes(&current.messages[..previous.messages.len()]));
    let last = current.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert!(matches!(&last.blocks[..], [Block::Text { text }] if text == "continue"));
    for wire in [
        harness_providers::anthropic::build_anthropic_payload(current, &Default::default()).unwrap(),
        harness_providers::responses::build_responses_payload(current, &Default::default()).unwrap(),
        harness_providers::chat_completions::build_chat_completions_payload(current, &Default::default()).unwrap(),
    ] {
        let wire = wire.to_string();
        assert!(!wire.contains("Context hint:") && !wire.contains("Context urge:"));
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_watermarks_stay_silent_in_a_fresh_epoch_after_restart() {
    let f = Fixture::new();
    f.service
        .provider_set_context_window(&f.admin, json!({"provider_id":"test","context_window":216_000}))
        .await
        .unwrap();
    let sid = f.create();
    // Cross the soft watermarks, manually switch, then restart in the fresh epoch.
    for (i, tokens) in [90_000, 130_000].into_iter().enumerate() {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "checkpoint".into() },
            ModelEvent::Usage { usage: harness_types::TokenUsage { input_tokens: tokens, ..Default::default() } },
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("epoch-one-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    assert!(f.events(&sid, "context.handoff_advised").is_empty());
    let old_epoch =
        reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap().tower_state.epoch_id;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("new-epoch", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"})),
        )
        .await
        .unwrap();
    let replayed = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
    assert_ne!(replayed.tower_state.epoch_id, old_epoch);
    assert_eq!(replayed.tower_state.handoff_advice_level, 0);
    assert!(replayed.tower_state.handoff_advice_prompt.is_none());
    let restart = f.restart();
    for (i, tokens) in [90_000, 90_000, 130_000, 130_000].into_iter().enumerate() {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "after restart".into() },
            ModelEvent::Usage { usage: harness_types::TokenUsage { input_tokens: tokens, ..Default::default() } },
        ]);
        restart
            .turn_send(
                &f.admin,
                command(
                    &format!("epoch-two-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(f.events(&sid, "context.handoff_advised").is_empty());
        let state = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
        assert_eq!(state.tower_state.handoff_advice_level, 0);
        assert!(state.tower_state.handoff_advice_prompt.is_none());
    }
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    for pair in requests[2..].windows(2) {
        assert_soft_watermarks_leave_request_unchanged(&pair[0], &pair[1]);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_handoff_advice_replay_keeps_only_epoch_scoped_status() {
    for source in ["activation", "checkpoint", "malformed", "missing"] {
        let f = Fixture::new();
        let sid = f.create();
        let append = |kind: &str, payload: Value| {
            if kind != "run.started" {
                serde_json::from_value::<PersistentEvent>(json!({"type":kind,"data":payload})).unwrap();
            }
            append_internal_event(&f.service.dispatcher, &sid, kind, None, payload, None, auth::now_ms()).unwrap();
        };
        let advice = |epoch: &str, level: &str| {
            append(
                "context.handoff_advised",
                json!({"epoch_id":epoch,"level":level,"current_usage_tokens":130_000,"effective_limit":180_000,"message":format!("{epoch}-{level}")}),
            )
        };
        let replay =
            || reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap().tower_state;
        advice("epoch-1", "urge");
        assert_eq!(replay().handoff_advice_level, 2);
        let bytes = if source == "malformed" {
            b"not a spec".to_vec()
        } else {
            serde_json::to_vec(&json!({"epoch_no":2,"epoch_id":"epoch-2","reason":"skeletal_handoff"})).unwrap()
        };
        let spec = if source == "missing" {
            harness_types::BlobRef::from_bytes(&bytes, "application/json")
        } else {
            f.service.store.put_blob(&bytes, "application/json").unwrap()
        };
        let apply_spec = || {
            if source == "checkpoint" {
                append(
                    "checkpoint.sealed",
                    json!({"checkpoint_id":"scope-cp","through_seq":0,"context_hash":spec.blake3,"file_change_cut":"0","is_tx_start":false}),
                );
            } else {
                append(
                    "context.activated",
                    json!({"epoch_id":"epoch-2","reason":"skeletal_handoff","context_spec_ref":spec}),
                );
            }
        };
        apply_spec();
        let state = replay();
        assert_eq!(state.epoch_id.as_str(), "epoch-2", "{source}");
        assert_eq!(state.handoff_advice_level, 0, "{source}");
        assert!(state.handoff_advice_prompt.is_none(), "{source}");
        // 迟到的旧窗口事件不能恢复旧去重级别；同窗口规格也不能清掉已发建议。
        // Late old-epoch events cannot restore old dedupe; same-epoch specs cannot clear emitted advice.
        advice("epoch-1", "urge");
        assert_eq!(replay().handoff_advice_level, 0);
        advice("epoch-2", "hint");
        apply_spec();
        assert_eq!(replay().handoff_advice_level, 1);
        assert!(replay().handoff_advice_prompt.is_none());
        append("run.started", json!({}));
        apply_spec();
        assert_eq!(replay().handoff_advice_level, 1);
        assert!(replay().handoff_advice_prompt.is_none());
        advice("epoch-2", "urge");
        assert_eq!(replay().handoff_advice_level, 2);
        assert!(replay().handoff_advice_prompt.is_none());
    }
}
