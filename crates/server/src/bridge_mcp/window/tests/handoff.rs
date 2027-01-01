//! The switch of a window: prepare, commit, refusal and failure.

use super::*;

#[tokio::test]
async fn failed_ledger_vetoes_only_this_batch_but_not_the_hard_limit() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    let request = || json!({"action":"new"});
    let boundary = |native| json!({"op":"prepare","native":native});
    let commit = |native, plan: &Value| json!({"op":"commit","native":native,"token":plan["token"]});
    let good = || json!({"task_id":"t","title":"Work","status":"in_progress","text":"checkpoint","next_step":"verify"});
    let too_long = "字".repeat(TEXT_MAX_BYTES / 3 + 1);
    let bad = || json!({"task_id":"t","title":"Work","status":"in_progress","text":too_long,"next_step":"retry"});
    // A fresh durable checkpoint must not mask a failed update, in either tool ordering.
    turn.observe(&json!({"native":"old","request":"m0","tokens":50})).await.unwrap();
    assert_eq!(turn.execute_tool(&reg, "ledger_append", good()).await.unwrap()["recorded"], true);
    let error = turn.execute_tool(&reg, "ledger_append", bad()).await.unwrap_err();
    assert_eq!(error, format!("text is {} UTF-8 bytes; maximum is {TEXT_MAX_BYTES} bytes", TEXT_MAX_BYTES + 3));
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap_err(), LEDGER_BATCH_FAILED);
    assert_eq!(turn.control(&reg, boundary("old")).await.unwrap()["switch"], false);

    // Already above the force reminder line, but one token short of the actual hard limit.
    turn.observe(&json!({"native":"old","request":"m1","tokens":99})).await.unwrap();
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap()["requested"], true);
    assert!(turn.execute_tool(&reg, "ledger_append", bad()).await.is_err());
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap_err(), LEDGER_BATCH_FAILED);
    let rejected = turn.control(&reg, boundary("old")).await.unwrap();
    assert_eq!(rejected["switch"], false);
    assert_eq!(rejected["ledger_rejected"], LEDGER_BATCH_FAILED);
    assert!(rejected.get("token").is_none());
    assert!(!turn.was_switched("old").unwrap());
    let entries = turn.entries(Some("t")).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["text"], "checkpoint");

    // Do not replay the rejected switch. Only a new explicit request should commit.
    turn.observe(&json!({"native":"old","request":"m2","tokens":99})).await.unwrap();
    assert_eq!(turn.control(&reg, boundary("old")).await.unwrap()["switch"], false);
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap()["requested"], true);
    let retry = turn.control(&reg, boundary("old")).await.unwrap();
    assert_eq!(retry["switch"], true);
    assert_eq!(turn.control(&reg, commit("next", &retry)).await.unwrap()["committed"], true);

    // Even a vetoed pending request cannot prevent the hard-limit guard at exactly 100%.
    turn.observe(&json!({"native":"next","request":"m3","tokens":100})).await.unwrap();
    assert_eq!(turn.execute_tool(&reg, "ledger_append", good()).await.unwrap()["recorded"], true);
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap()["requested"], true);
    assert!(turn.execute_tool(&reg, "ledger_append", bad()).await.is_err());
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap_err(), LEDGER_BATCH_FAILED);
    let forced = turn.control(&reg, boundary("next")).await.unwrap();
    assert_eq!(forced["switch"], true);
    assert_eq!(turn.control(&reg, commit("final", &forced)).await.unwrap()["committed"], true);
    let reasons = turn
        .store
        .read_with(|db| {
            let mut q = db.prepare(
                "SELECT json_extract(payload_json,'$.reason') FROM event
            WHERE stream_id=?1 AND type=?2 ORDER BY seq",
            )?;
            let rows = q.query_map((&turn.session, SWITCH), |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(reasons, ["requested", "force"]);
    finish.await;
}

#[tokio::test]
async fn the_first_message_of_a_new_window_has_the_rule_of_the_session() {
    let (_dir, turn, reg, _finish) = active_window_fixture().await;
    let source = json!({"device_id": "d", "device_label": "Desk", "seq": "7", "at_ms": 1});
    let rule = json!({"text": "Never touch the changelog.", "source": source, "applies_to": "native_api"});
    let changed = json!({"revision_reason": "session.constraint", "patch": {"session_constraint": rule}});
    turn.event("session.changed", changed).unwrap();
    turn.observe(&json!({"native": "old", "request": "m0", "tokens": 100})).await.unwrap();
    let ledger = json!({"task_id": "t", "title": "Work", "status": "in_progress", "text": "half", "next_step": "the other half"});
    turn.execute_tool(&reg, "ledger_append", ledger).await.unwrap();
    let plan = turn.control(&reg, json!({"op": "prepare", "native": "old"})).await.unwrap();
    let prompt = plan["prompt"].as_str().unwrap_or_else(|| panic!("no new window: {plan}"));
    assert_eq!(prompt.matches("Never touch the changelog.").count(), 1, "{prompt}");
}

#[tokio::test]
async fn review_fresh_request_precedes_prompt_to_refresh_ledger() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, turn) = fixture();
    let reg = review_registration();
    turn.observe(&json!({"native":"old","request":"m","tokens":95})).await.unwrap();
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap(), json!({"switch":false}));
    let approved = turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap();
    assert_eq!(approved["requested"], true);
    // No actor in this fixture: hitting the preview is proof we selected the switch, not a nudge.
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap_err(), "No session actor");
}

#[tokio::test]
async fn review_failed_voluntary_attempt_does_not_disable_hard_limit() {
    let (_dir, turn) = fixture();
    let reg = review_registration();
    let failed = |forced| Pending {
        token: "t".into(),
        epoch: "epoch-1".into(),
        old: "old".into(),
        forced,
        resume: false,
        tokens: 100,
        first_sdk_request: None,
        compressed_handoff: false,
    };
    turn.observe(&json!({"native":"old","request":"m","tokens":101})).await.unwrap();
    turn.state.lock().await.pending = Some(failed(false));
    turn.control(&reg, json!({"op":"failed","message":"candidate startup failed"})).await.unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap_err(), "No session actor");
    turn.state.lock().await.pending = Some(failed(true));
    turn.control(&reg, json!({"op":"failed","message":"hard attempt failed"})).await.unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap()["switch"], false);
}

#[test]
fn atomic_native_commit_is_visible_in_restart_replay() {
    let (_dir, turn) = fixture();
    let sid = SessionId::new("s");
    let mut tower = TowerEngine::new(ContextAssemblyConfig::default());
    let note = LedgerNoteEntry {
        id: "bridge-ledger-one".into(),
        kind: "progress".into(),
        task_key: Some("a".into()),
        status: Some("active".into()),
        content: "Work continues at the anchor".into(),
        evidence_seq: None,
        is_pinned: false,
    };
    harness_runtime::rewind::execute_store_record_note(&turn.store, &sid, &note).unwrap();
    tower.upsert_note(note.clone());
    let features = HarnessFeatures::default();
    assert!(features.enable_skeletal_handoff);
    let out = harness_runtime::rewind::execute_store_bridge_handoff(
        &turn.store,
        &sid,
        &mut tower,
        &features,
        &[],
        0,
        serde_json::from_value::<NativeHandoffCommit>(json!({
            "backend_kind":"claude-bridge","run_id":"r","old_ref":"old","new_ref":"new",
            "token":"token","input_tokens":256_000,"forced":true,"system_prompt":"Pinned prefix\n\n原文",
        }))
        .unwrap(),
    )
    .unwrap();
    let restored = reconstruct_session_context_from_events(&turn.store, &sid).unwrap();
    assert_eq!(restored.tower_state.epoch_id, out.handoff.new_epoch_id);
    assert!(restored.tower_state.notes.iter().any(|n| n == &note));
    turn.store.read_with(|c| {
        let native: String=c.query_row("SELECT json_extract(value_json,'$.native_ref') FROM meta WHERE key='provider_resume:claude-bridge:s'",[],|r|r.get(0))?;
        let ack_matches: bool=c.query_row("SELECT CAST(m.value_json AS INTEGER)=e.gseq FROM meta m JOIN event e ON e.stream_id='s' AND e.type='context.activated' WHERE m.key='context_ack:claude-bridge:s'",[],|r|r.get(0))?;
        assert_eq!(native,"new");
        let prefix: Option<String> = c.query_row("SELECT json_extract(value_json,'$.system_prompt') FROM meta WHERE key='provider_resume:claude-bridge:s'",[],|r|r.get(0))?;
        assert_eq!(prefix.as_deref(), Some("Pinned prefix\n\n原文"));
        assert!(ack_matches);
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn resumed_child_switches_before_its_first_request_only_past_the_force_line() {
    let (_dir, mut turn) = fixture();
    let reg = review_registration();
    let resume = json!({"op":"prepare_resume","native":"old"});
    // A session from before rollover existed has nothing recorded here: only the bridge's transcript reading.
    turn.rollover_budget = Some(4);
    assert!(turn.bridge_options("http://localhost/mcp/tool", Some("old")).await.get("resume_input_tokens").is_none());
    assert_eq!(turn.control(&reg, resume.clone()).await.unwrap(), json!({"switch":false}), "unknown size");
    let legacy = json!({"op":"prepare_resume","native":"older","tokens":95});
    assert_eq!(turn.control(&reg, legacy).await.unwrap_err(), "No session actor");
    turn.rollover_budget = None;
    // A window without observed state falls back to its recorded usage.
    turn.event("context.usage", json!({"context_tokens":95})).unwrap();
    assert_eq!(turn.control(&reg, resume.clone()).await.unwrap(), json!({"switch":false}), "main session");
    turn.rollover_budget = Some(0);
    assert_eq!(turn.control(&reg, resume.clone()).await.unwrap(), json!({"switch":false}), "no budget");
    assert!(!turn.budget_exhausted());
    turn.rollover_budget = Some(4);
    // No actor in this fixture: reaching the preview proves the switch was selected.
    assert_eq!(turn.control(&reg, resume.clone()).await.unwrap_err(), "No session actor");
    turn.observe(&json!({"native":"old","request":"small","tokens":50})).await.unwrap();
    assert_eq!(turn.bridge_options("http://localhost/mcp/tool", Some("old")).await["resume_input_tokens"], 50);
    assert!(turn
        .bridge_options("http://localhost/mcp/tool", Some("different"))
        .await
        .get("resume_input_tokens")
        .is_none());
    assert_eq!(turn.control(&reg, resume.clone()).await.unwrap(), json!({"switch":false}), "observed window wins");
    turn.observe(&json!({"native":"old","request":"large","tokens":400})).await.unwrap();
    assert_eq!(turn.control(&reg, resume).await.unwrap_err(), "No session actor");
}

#[test]
fn first_sdk_request_counts_framing_and_ignores_bad_measurements() {
    let user = "继续 🧪\n\nCurrent disk anchors:\nnot a section";
    let tower = "中文";
    let history = "旧对话";
    let (prompt, metrics) = prepare_prompt([user, tower, "[]", "", "[]"], "", "", Some(history), 3);
    let text = &*HANDOFF_PROMPT;
    let expected = [
        &text.intro,
        &text.request,
        user,
        &text.tower,
        tower,
        &text.ledger,
        "[]",
        &text.anchors,
        &text.actions,
        "[]",
        &text.resume_history,
        history,
        HANDOFF_NEXT,
    ]
    .concat();
    assert_eq!(prompt, expected);
    let submitted = json!({"text_utf8_bytes":prompt.len(), "image_count":2, "ignored":"do not copy"});
    let public = serde_json::to_value(confirm_first_sdk_request(metrics.clone(), &submitted).unwrap()).unwrap();
    assert_eq!(public["text_utf8_bytes"], prompt.len());
    assert_eq!(public["request_bytes"], user.len() + "\n\nContinuation request:\n".len());
    assert_eq!(public["tower_bytes"], tower.len() + "\n\nMemory tower and prior decisions:\n".len());
    assert_eq!(public["image_count"], 2);
    assert_eq!(public["switch_mode"], 3);
    assert!(public.get("team_bytes").is_none());
    let tail_bytes = "\n\n[Team updates]\n决定".len();
    let wit = json!({"text_utf8_bytes": prompt.len() + tail_bytes, "team_bytes":tail_bytes,"image_count":2});
    let witnessed = confirm_first_sdk_request(metrics.clone(), &wit).unwrap();
    assert_eq!(witnessed.text_utf8_bytes, (prompt.len() + tail_bytes) as u64);
    assert_eq!(witnessed.image_count, 2);
    let labels = "[来源：甲.png][Original image #1][Original image #2: same bytes as #1]".len();
    let total = prompt.len() + tail_bytes + labels;
    let mut images = json!({"text_utf8_bytes": total, "team_bytes":tail_bytes, "image_count":1,
        "image_reference_bytes":labels});
    let confirmed = confirm_first_sdk_request(metrics.clone(), &images).unwrap();
    assert_eq!(confirmed.text_utf8_bytes, total as u64);
    assert_eq!(confirmed.image_count, 1);
    assert!(serde_json::to_value(confirmed).unwrap().get("image_reference_bytes").is_none());
    images["image_count"] = json!(0);
    assert!(confirm_first_sdk_request(metrics.clone(), &images).is_none());
    images["image_count"] = json!(1);
    for invalid in [json!(labels - 1), json!(-1), json!("path"), json!(null)] {
        images["image_reference_bytes"] = invalid;
        assert!(confirm_first_sdk_request(metrics.clone(), &images).is_none());
    }
    let oversized = 2 * 1024 * 1024 + 1;
    images["image_reference_bytes"] = json!(oversized);
    images["text_utf8_bytes"] = json!(prompt.len() + tail_bytes + oversized);
    assert!(confirm_first_sdk_request(metrics.clone(), &images).is_none());
    assert!(public.as_object().unwrap().values().all(Value::is_u64));
    assert!(confirm_first_sdk_request(metrics.clone(), &json!({})).is_none());
    assert!(
        confirm_first_sdk_request(metrics.clone(), &json!({"text_utf8_bytes":prompt.len(),"image_count":-1})).is_none()
    );
    assert!(confirm_first_sdk_request(metrics, &json!({"text_utf8_bytes":prompt.chars().count(),"image_count":0}))
        .is_none());
    let (_, ordinary) = prepare_prompt(["", "", "[]", "", "[]"], "", "", None, 0);
    assert_eq!(ordinary.unwrap().resume_history_bytes, 0);
}

#[tokio::test]
async fn boundary_rejection_is_explained_once_and_does_not_switch_a_later_batch() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, turn) = fixture();
    let reg = review_registration();
    turn.observe(&json!({"native":"old","request":"m","tokens":70})).await.unwrap();
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap();
    turn.event(ACTION, json!({"mutated":true})).unwrap();
    let veto = turn.prepare(&reg, &json!({"native":"old"})).await.unwrap();
    assert_eq!(veto["switch"], false);
    assert!(veto["switch_rejected"].as_str().unwrap().contains("stale"));
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap(), json!({"switch":false}));
}

#[tokio::test]
async fn failed_handoff_retries_only_once_after_a_changed_ledger_and_resets_on_commit() {
    use harness_runtime::{
        FakeBackend, FakeStepScript, FakeToolRunner, SessionActorConfig, SessionActorHandle, TierRouterConfig,
        TurnRequest,
    };
    use harness_types::{ProviderId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget};
    use tokio::sync::Notify;

    let (_dir, mut turn) = fixture();
    let sid = SessionId::new(&turn.session);
    let router = TierRouterConfig {
        session_id: sid.clone(),
        baseline_tier: Tier::Low,
        tier_bindings: vec![TierBindingInfo {
            tier: Tier::Low,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fixture"),
                model_id: "fixture".into(),
                default_thinking: ThinkingLevel::Off,
            },
            fallback: None,
        }],
        enabled_pool: vec![],
    };
    let config = SessionActorConfig::new(sid, HarnessFeatures::default(), router)
        .with_store(Arc::new(turn.store.clone()))
        .with_context_config(ContextAssemblyConfig::default());
    let backend = Arc::new(FakeBackend::default());
    let (started, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let ready = started.notified();
    backend.push_script(FakeStepScript::text("done").with_barriers(started.clone(), release.clone()));
    let actor = SessionActorHandle::spawn(config, backend.clone(), Arc::new(FakeToolRunner::new())).unwrap();
    let done = actor.submit_turn_channel(TurnRequest::new("Keep working")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), ready).await.expect("fake turn started");
    turn.run = backend.recorded_requests()[0].run_id.to_string();
    let mut reg = review_registration();
    reg.actor = Some(actor.downgrade());

    let request = || json!({"action":"new"});
    let ledger = |next_step| {
        json!({"task_id":"task","title":"Work","status":"in_progress",
        "text":"A real checkpoint","next_step":next_step})
    };
    turn.observe(&json!({"native":"old","request":"m1","tokens":75})).await.unwrap();
    turn.execute_tool(&reg, "ledger_append", ledger("Run tests")).await.unwrap();
    for (step, rejected) in [("Run tests", "new progress"), ("Report test results", "no more voluntary retries")] {
        turn.execute_tool(&reg, "context", request()).await.unwrap();
        assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap()["switch"], true);
        turn.control(&reg, json!({"op":"failed","message":"candidate failed"})).await.unwrap();
        assert!(!turn.state.lock().await.model_requested);
        turn.execute_tool(&reg, "ledger_append", ledger(step)).await.unwrap();
        assert!(turn.execute_tool(&reg, "context", request()).await.unwrap_err().contains(rejected));
        turn.execute_tool(&reg, "ledger_append", ledger("Inspect test results")).await.unwrap();
    }
    turn.observe(&json!({"native":"old","request":"m2","tokens":101})).await.unwrap();
    let forced = turn.prepare(&reg, &json!({"native":"old"})).await.unwrap();
    turn.commit(&reg, &json!({"token":forced["token"],"native":"new"})).await.unwrap();
    {
        let state = turn.state.lock().await;
        assert_eq!(state.rollovers, 1);
        assert!(!state.model_requested && !state.voluntary_retry_used && !state.observed);
        assert!(state.failed_requested_native.is_none() && state.failed_hard_native.is_none());
    }
    release.notify_one();
    done.await.unwrap().unwrap();
    actor.shutdown().await.unwrap();
}

/// The page shows the advice of an API window and hides the one of a Claude window, which the bridge shows itself.
#[tokio::test]
async fn the_events_of_a_window_name_the_channel_they_come_from() {
    for (in_turn, source) in [(true, "api"), (false, "claude_sdk")] {
        let (_dir, mut turn) = fixture();
        turn.in_turn = in_turn;
        turn.limit = 256_000;
        turn.cost_hint_tokens = 100_000;
        let window = Window { native: "new".into(), tokens: 130_000, requests: 1, ..Window::default() };
        let mut state = State { window: window.clone(), ..State::default() };
        turn.cost_advice(&mut state).unwrap();
        turn.event(SWITCH, json!({"new_native_session":"new"})).unwrap();
        turn.event("context.bridge_ledger", json!({"native":"new"})).unwrap();
        assert!(turn.voluntary(&window, true).unwrap().unwrap().contains("cooldown"));
        let sources = turn
            .store
            .read_with(|c| {
                let mut rows = c.prepare("SELECT type,json_extract(payload_json,'$.source') FROM event WHERE type LIKE 'context.handoff_%' ORDER BY seq")?;
                let rows = rows.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        let expected =
            ["context.handoff_advised", "context.handoff_rejected"].map(|kind| (kind.to_owned(), source.to_owned()));
        assert_eq!(sources, expected);
    }
}

/// The limit of the model can change within a turn while a tool call is still busy with the old controller.
#[tokio::test]
async fn a_rebuilt_controller_keeps_the_counters_that_a_tool_call_holds() {
    let (_dir, previous) = fixture();
    let (_other_dir, next) = fixture();
    let mut held = previous.state.lock().await;
    held.window.requests = 7;
    let next = next.inherit(&previous);
    held.rollovers = 2;
    drop(held);
    let state = next.state.lock().await;
    assert_eq!((state.window.requests, state.rollovers), (7, 2));
}

#[tokio::test]
async fn a_declined_safety_or_automatic_switch_says_why() {
    let (_dir, turn) = fixture();
    let mut turn = turn.with_route("test".into(), "model".into(), None);
    let reg = review_registration();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    let pending = Pending {
        token: "t".into(),
        epoch: "e".into(),
        old: "old".into(),
        forced: false,
        resume: false,
        tokens: 75,
        first_sdk_request: None,
        compressed_handoff: false,
    };
    turn.state.lock().await.pending = Some(pending);
    let safety = json!({"op":"prepare_safety","native":"old"});
    let plan = turn.control(&reg, safety.clone()).await.unwrap();
    assert_eq!(
        (&plan["switch"], plan["reason"].as_str().unwrap().contains("already")),
        (&json!(false), true),
        "{plan}"
    );
    turn.state.lock().await.pending = None;

    turn.after_turn = Some(AutoHandoff {
        native: "old".into(),
        depth: 1,
        origin_run: "r".into(),
        input_seq: 0,
        finished_seq: 0,
        provider_id: "test".into(),
        model_id: "model".into(),
        by_actor: false,
    });
    turn.event("input.enqueued", json!({"input_id":"later","role":"user"})).unwrap();
    let plan = turn.control(&reg, json!({"op":"prepare_auto"})).await.unwrap();
    assert_eq!(plan["switch"], false);
    assert!(plan["reason"].as_str().unwrap().contains("new message"), "{plan}");

    reg.turn_cancel.lock().unwrap().cancel();
    let plan = turn.control(&reg, safety).await.unwrap();
    assert_eq!(plan, json!({"switch":false,"reason":"the run was cancelled"}));
}

#[tokio::test]
async fn native_and_claude_handoffs_carry_the_same_ledger_standing_actions_and_next_step() {
    let (_dir, claude, reg, finish) = active_window_fixture().await;
    claude.observe(&json!({"native":"old","request":"m","tokens":10})).await.unwrap();
    claude.finish_tool("run_code", json!({"code":"one"}), &ToolExecResult::ok_readonly("done one"), false).await;
    claude.execute_tool(&reg, "ledger_append", progress_entry()).await.unwrap();
    claude.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap();
    let plan = claude.control(&reg, json!({"op":"prepare","native":"old"})).await.unwrap();
    let expected = plan["prompt"].as_str().unwrap();
    let native = api_turn(&claude);
    let prompt = native.switched(&reg, &[]).await;
    let tail = |text: &str| text.split_once("\n\nStanding requirements").unwrap().1.to_owned();
    assert_eq!(tail(&prompt), tail(expected));
    let intro = |text: &str| text.split_once("\n\nContinuation request:").unwrap().0.to_owned();
    assert_eq!(intro(&prompt), intro(expected));
    assert_eq!(prompt.matches("Always run the self check.").count(), 1);
    assert!(prompt.contains("done one") && prompt.ends_with(HANDOFF_NEXT), "{prompt}");
    finish.await;
}

#[tokio::test]
async fn native_context_new_uses_the_claude_checks_and_the_next_window_needs_its_own_ledger() {
    let (_dir, claude, reg, finish) = active_window_fixture().await;
    let turn = api_turn(&claude);
    let batch = |tokens| WindowBoundary { input_tokens: tokens, ..Default::default() };
    let new = json!({"action":"new"});
    assert!(turn.execute_tool(&reg, "context", new.clone()).await.unwrap_err().contains("Ledger is stale"));
    assert_eq!(turn.boundary(&reg, &batch(10)).await, WindowVerdict::Stay(None));
    turn.execute_tool(&reg, "ledger_append", progress_entry()).await.unwrap();
    turn.execute_tool(&reg, "ledger_append", json!({"task_id":"bad"})).await.unwrap_err();
    assert_eq!(turn.execute_tool(&reg, "context", new.clone()).await.unwrap_err(), LEDGER_BATCH_FAILED);
    assert_eq!(turn.boundary(&reg, &batch(10)).await, WindowVerdict::Stay(None));
    assert_eq!(turn.execute_tool(&reg, "context", new.clone()).await.unwrap()["requested"], true);
    assert_eq!(turn.boundary(&reg, &batch(10)).await, WindowVerdict::Switch);
    turn.switched(&reg, &[]).await;
    let status = turn.execute_tool(&reg, "context", json!({"action":"status"})).await.unwrap();
    assert_eq!(
        (status["ledger_fresh"].as_bool(), status["requests_in_window"].as_u64(), status["input_tokens"].as_u64()),
        (Some(false), Some(0), Some(0))
    );
    assert!(turn.execute_tool(&reg, "context", new).await.unwrap_err().contains("Ledger is stale"));
    // A rebuilt controller still knows that this is the second window.
    assert_eq!(api_turn(&claude).state.lock().await.window.native, turn.state.lock().await.window.native);
    finish.await;
}

#[tokio::test]
async fn the_next_window_learns_what_the_programs_have_stored() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    let prompt = turn.handoff_prompt(&reg, &[]).await.unwrap();
    assert!(!prompt.contains("Stored by your programs"), "{prompt}");
    let long = json!("字".repeat(500)).to_string();
    turn.store
        .write_with(move |tx, _| {
            let function = json!({"$function": "async (cmd) => {\n  return (await h.sh(cmd)).output;\n}"}).to_string();
            for (key, text) in [("run", function.as_str()), ("check", "\"npm test\""), ("long", long.as_str())] {
                harness_store::stored_values::set(tx, "s", key, Some(text))?;
            }
            harness_store::stored_values::set(tx, "s", "gone", Some("1"))?;
            harness_store::stored_values::set(tx, "s", "gone", None)
        })
        .unwrap();
    let prompt = turn.handoff_prompt(&reg, &[]).await.unwrap();
    let listed = format!(
        "\n\nStored by your programs, each still there for load(key):\n- \"check\": \"npm test\"\n- \"long\": \"{}…\n\
         - \"run\": async (cmd) => {{ return (await h.sh(cmd)).output; }}\n",
        "字".repeat(79),
    );
    assert!(prompt.contains(&listed), "{prompt}");
    finish.await;
}

#[test]
fn the_words_of_the_user_and_the_pins_stay_text_when_the_overview_is_drawn() {
    let tower = "### pins\n- 📌 [PIN:rule] keep: exact\n- [note:x] an idea\n\n### recent\n[#3 USER] first\n- a point\n# a heading\n[#4 ASSISTANT] done\nmore\n[#5 USER] go on";
    let (kept, rest) = crate::text_picture::split_tower(tower);
    assert_eq!(kept, "- 📌 [PIN:rule] keep: exact\n[#3 USER] first\n- a point\n# a heading\n[#5 USER] go on\n");
    assert_eq!(rest, "### pins\n- [note:x] an idea\n\n### recent\n[#4 ASSISTANT] done\nmore\n");
}

#[tokio::test]
async fn a_new_window_gets_a_long_overview_as_pictures() {
    let (_dir, turn, mut reg, _finish) = active_window_fixture().await;
    turn.observe(&json!({"native": "old", "request": "m0", "tokens": 100})).await.unwrap();
    let ledger = json!({"task_id": "t", "title": "Work", "status": "in_progress", "text": "half", "next_step": "the other half"});
    turn.execute_tool(&reg, "ledger_append", ledger).await.unwrap();
    for i in 0..8 {
        let action = json!({"name":"run_code","input":format!("step {i}; ").repeat(60),
            "output":format!("result {i}; ").repeat(80),"is_error":false});
        turn.event(ACTION, action).unwrap();
    }
    let plain = turn.control(&reg, json!({"op": "prepare", "native": "old"})).await.unwrap();
    assert_eq!(plain["pictures"], json!([]));
    reg.text_pictures = Some(crate::text_picture::Reader::new("claude-opus-5-6", None));
    let drawn = turn.control(&reg, json!({"op": "prepare", "native": "old"})).await.unwrap();
    assert_eq!(drawn["pictures"][1]["source"]["media_type"], "image/png");
    let (plain, drawn) = (plain["prompt"].as_str().unwrap(), drawn["prompt"].as_str().unwrap());
    assert!(plain.contains("result 3") && !drawn.contains("result 3"));
    assert!(drawn.contains("the other half"), "the ledger stays text");
}

#[tokio::test]
async fn long_programs_are_drawn_only_with_the_option_and_the_rules_are_said_once() {
    let (_dir, turn, mut reg, finish) = active_window_fixture().await;
    turn.observe(&json!({"native": "old", "request": "m0", "tokens": 100})).await.unwrap();
    let code = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n".repeat(100);
    let ask = json!({"op": "draw_programs", "native": "old",
        "programs": [{"id": "long", "code": code}, {"id": "short", "code": "print(1)"}]});
    reg.text_pictures = Some(crate::text_picture::Reader::new("claude-opus-5-6", None));
    assert_eq!(turn.control(&reg, ask.clone()).await.unwrap()["programs"], json!([]));

    reg.program_pictures = true;
    let first = turn.control(&reg, ask.clone()).await.unwrap();
    assert_eq!(first["programs"].as_array().unwrap().len(), 1);
    assert_eq!(first["programs"][0]["blocks"][1]["source"]["media_type"], "image/png");
    assert_ne!(first["rules"], "");
    assert_eq!(turn.control(&reg, ask.clone()).await.unwrap()["rules"], "");
    turn.control(&reg, json!({"op": "drop_programs"})).await.unwrap();
    assert_eq!(turn.control(&reg, ask).await.unwrap()["rules"], first["rules"]);
    finish.await;
}

#[test]
fn hybrid_plan_keeps_active_constraints_decisions_anchors_progress_and_guarded_numbers() {
    let old = "This older detail is useful reference only. ".repeat(60);
    let standing =
        "Never modify the file.\n\nTask ledger (latest per task):\nThis marker is part of the standing rules.";
    let request = "Original user constraints are exact.";
    let ledger = json!([
        {"task_id":"active","status":"in_progress","title":"Work","text":"Current edit decision","next_step":"Inspect exact file","evidence":[101]},
        {"task_id":"decision","status":"done","title":"Decision","text":"Decision: always retain the exact rule","evidence":[102]},
        {"task_id":"old","status":"done","title":"Done","text":format!("{old}; 17mm→1mm, 14/30 examples"),"evidence":[103]}
    ]).to_string();
    let actions = json!([
        {"seq":201,"name":"run_code","is_error":false,"recorded_progress_excerpt":true,"result":"Exact progress snapshot"},
        {"seq":202,"name":"run_code","is_error":false,"input":json!({"code":"load('key-099')"}).to_string(),"output":old},
    ]);
    let actions_text = actions.to_string();
    let experience = format!("Experience notes from earlier windows\nE1 {old}\nE2 19mm→1mm");
    let stored = (0..100).map(|i| (format!("key-{i:03}"), "1".into())).collect();
    let sections = [request, "tower", "", "Exact disk anchor", &actions_text];
    let sections = [sections[0], sections[1], &ledger, sections[3], sections[4]];
    let plain = prepare_prompt(sections, standing, &join_experience(&experience, &stored), None, 1).0;
    let reader = crate::text_picture::Reader::new("gpt-6.3-astra", None);
    let (plan, _) = hybrid_plan(&plain, sections, standing, &experience, &stored, &actions, None, 1, reader).unwrap();
    assert!(plan.matches(&plain));
    for exact in [
        request,
        standing,
        "Current edit decision",
        "Inspect exact file",
        "Decision: always retain the exact rule",
        "Exact disk anchor",
        "Exact progress snapshot",
        "17mm→1mm, 14/30 examples",
        "19mm→1mm",
        "key-099",
        "E1, E2",
        "103",
        "202",
        "ledger_read(stored_keys:",
    ] {
        assert!(plan.core.contains(exact), "missing exact text {exact}");
    }
    assert!(!plan.core.contains(&old), "historical detail is not repeated as text");
    assert!(plan.archive.contains(&old));
    assert!(!plan.archive.contains(standing));
    assert!(plain.contains(&old)); // canonical prompt remains the original
    assert_eq!(stored.len(), 100);
}

#[tokio::test]
async fn hybrid_native_handoff_records_a_plan_and_never_changes_the_canonical_prompt() {
    let (_dir, turn, mut reg, finish) = active_window_fixture().await;
    let standing = "Current rule: keep original, even if another note says archive.";
    let entry = json!({"task_id":"active","title":"Work","status":"in_progress","text":"Current edit",
        "next_step":"Inspect next file","standing":standing});
    turn.execute_tool(&reg, "ledger_append", entry).await.unwrap();
    for i in 0..8 {
        turn.event(
            ACTION,
            json!({"name":"run_code","input":format!("step {i}; ").repeat(60),
            "output":format!("historical result {i}; ").repeat(70),"is_error":false}),
        )
        .unwrap();
    }
    let plain = turn.handoff_prompt(&reg, &[]).await.unwrap();
    assert!(crate::text_picture::handoff::Plan::load(&turn.store, &turn.session).is_empty());
    reg.handoff_pictures = Some(crate::text_picture::Reader::new("gpt-6.3-astra", None));
    let on = turn.handoff_prompt(&reg, &[]).await.unwrap();
    assert_eq!(plain, on, "canonical note must not be rewritten");
    let plans = crate::text_picture::handoff::Plan::load(&turn.store, &turn.session);
    assert!(plans
        .iter()
        .any(|plan| plan.matches(&on) && plan.core.contains(standing) && plan.archive.contains("historical result")));
    assert!(crate::text_picture::handoff::Plan::load(&turn.store, "other-session").is_empty());
    finish.await;
}

#[tokio::test]
async fn hybrid_sdk_handoff_is_opt_in_and_falls_back_without_recovery_catalog() {
    let (_dir, mut turn, mut reg, finish) = active_window_fixture().await;
    turn.observe(&json!({"native":"old","request":"m0","tokens":100})).await.unwrap();
    let entry = json!({"task_id":"active","title":"Work","status":"in_progress","text":"Current edit","next_step":"Inspect next file"});
    turn.execute_tool(&reg, "ledger_append", entry).await.unwrap();
    for i in 0..8 {
        turn.event(
            ACTION,
            json!({"name":"run_code","input":format!("step {i}; ").repeat(60),
            "output":format!("historical result {i}; ").repeat(70),"is_error":false}),
        )
        .unwrap();
    }
    let plain = turn.control(&reg, json!({"op":"prepare","native":"old"})).await.unwrap();
    assert_eq!(plain["pictures"], json!([]));
    reg.handoff_pictures = Some(crate::text_picture::Reader::new("claude-opus-5-6", None));
    let missing = turn.control(&reg, json!({"op":"prepare","native":"old"})).await.unwrap();
    assert_eq!(missing["prompt"], plain["prompt"]);
    assert_eq!(missing["pictures"], plain["pictures"]);
    let mut tools = definitions(false);
    add_stored_lookup(&mut tools, "inputSchema");
    turn.catalog = reg.pin(tools).id;
    let drawn = turn.control(&reg, json!({"op":"prepare","native":"old"})).await.unwrap();
    assert!(drawn["pictures"].as_array().unwrap().iter().any(|value| value["type"] == "image"), "{drawn}");
    let prompt = drawn["prompt"].as_str().unwrap();
    assert!(prompt.contains("Inspect next file"));
    assert!(prompt.contains("Historical archive in the pictures"));
    assert!(!prompt.contains("historical result 3"));
    finish.await;
}

#[test]
fn stored_key_discovery_is_exact_paginated_and_session_scoped() {
    let (_dir, turn) = fixture();
    turn.store
        .write_with(|tx, _| {
            for i in 0..95 {
                harness_store::stored_values::set(tx, "s", &format!("prefix-{i:03}"), Some("42"))?;
            }
            harness_store::stored_values::set(tx, "s", "Prefix-000", Some("not this case"))?;
            harness_store::stored_values::set(tx, "other", "prefix-secret", Some("not this session"))
        })
        .unwrap();
    let first = read_ledger(&turn.store, "s", &json!({"stored_keys":"prefix-"}), false).unwrap();
    assert_eq!(first["keys"].as_array().unwrap().len(), 80);
    assert_eq!(first["next_after"], "prefix-079");
    let second =
        read_ledger(&turn.store, "s", &json!({"stored_keys":"prefix-","stored_after":first["next_after"]}), false)
            .unwrap();
    assert_eq!(second["keys"].as_array().unwrap().len(), 15);
    assert!(second["next_after"].is_null());
    assert!(!second.to_string().contains("secret"));
    let all = turn.store.read_with(|db| harness_store::stored_values::get(db, "s")).unwrap();
    assert_eq!(all.len(), 96);
    assert_eq!(all["prefix-094"], "42");
}
