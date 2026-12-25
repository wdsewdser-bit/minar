//! When a window is switched, and what the model hears before.

use super::*;

#[test]
fn configured_handoff_percentages_move_the_claude_window_levels() {
    let (_dir, turn) = fixture();
    assert_eq!([74, 75, 89, 90].map(|tokens| turn.level(tokens)), [1, 2, 2, 3]);
    let turn = turn.with_features(&HarnessFeatures {
        handoff_soft_remind_percent: Some(60),
        handoff_force_percent: Some(80),
        ..HarnessFeatures::default()
    });
    assert_eq!([59, 60, 79, 80].map(|tokens| turn.level(tokens)), [1, 2, 2, 3]);
}

#[tokio::test]
async fn dedup_high_context_hint_only_within_the_same_native_response() {
    let (_dir, turn) = fixture();
    let raw = json!({"logs":["keep"], "_harness_hint":{"rule":"high_context_stall",
        "message": crate::runtime_bridge::HIGH_CONTEXT_STALL_MESSAGE, "phase":"grace"}})
    .to_string();
    let ok = ToolExecResult::ok_readonly(raw.clone());
    let block = || vec![json!({"type":"text","text":format!("{raw}\nimage placeholder")})];
    turn.observe(&json!({"native":"old","request":"m1","tokens":1})).await.unwrap();
    let first = turn.hint_batch().await.unwrap();
    let mut error = block();
    let failed = ToolExecResult { is_error: true, ..ok.clone() };
    turn.dedup_high_context_hint(&first, &failed, &mut error).await;
    assert_eq!(error, block());
    let mut a = block();
    let mut b = block();
    tokio::join!(turn.dedup_high_context_hint(&first, &ok, &mut a), turn.dedup_high_context_hint(&first, &ok, &mut b));
    assert!(
        (a == block() && b[0]["text"] == "{\"logs\":[\"keep\"]}\nimage placeholder")
            || (b == block() && a[0]["text"] == "{\"logs\":[\"keep\"]}\nimage placeholder")
    );
    assert_eq!(ok.output, raw);
    let other =
        ToolExecResult::ok_readonly(json!({"_harness_hint":{"rule":"micro_hint_only","message":"keep"}}).to_string());
    let mut c = vec![json!({"text":other.output})];
    let unchanged = c.clone();
    turn.dedup_high_context_hint(&first, &other, &mut c).await;
    assert_eq!(c, unchanged);
    turn.observe(&json!({"native":"old","request":"m2","tokens":2})).await.unwrap();
    let next = turn.hint_batch().await.unwrap();
    let mut stale = block();
    let mut fresh = block();
    turn.dedup_high_context_hint(&first, &ok, &mut stale).await;
    turn.dedup_high_context_hint(&next, &ok, &mut fresh).await;
    assert_eq!(stale, block());
    assert_eq!(fresh, block());
}

#[tokio::test]
async fn soft_watermarks_and_hard_reminder_are_each_emitted_once() {
    let (_dir, turn) = fixture();
    let ok = ToolExecResult::ok_readonly("marker");
    turn.observe(&json!({"native":"old","request":"m1","tokens":50})).await.unwrap();
    let first = turn.finish_tool("run_code", json!({"code":"marker"}), &ok, false).await;
    assert_eq!(first.len(), 2);
    assert!(first[1].contains("50%"));
    assert!(first[0].starts_with("[#"));
    turn.observe(&json!({"native":"old","request":"m1","tokens":50})).await.unwrap();
    assert_eq!(turn.state.lock().await.window.requests, 1);
    turn.observe(&json!({"native":"old","request":"m2","tokens":75})).await.unwrap();
    let second = turn.finish_tool("run_code", json!({}), &ok, false).await;
    assert_eq!(second.len(), 2);
    assert!(second[1].contains("75%"));
    assert!(second[0].starts_with("[#"));
    let mut reopened = WindowTurn::new(
        turn.catalog.clone(),
        turn.session.clone(),
        "r2".into(),
        turn.backend.clone(),
        turn.store.clone(),
        turn.dispatcher.clone(),
        Some(100),
    )
    .unwrap();
    reopened.limit = 100;
    reopened.thresholds = ContextThresholds::default();
    assert_eq!(reopened.finish_tool("context", json!({}), &ok, false).await.len(), 0);
    reopened.observe(&json!({"native":"fresh","request":"m3","tokens":90})).await.unwrap();
    let hard = reopened.finish_tool("context", json!({}), &ok, false).await;
    assert_eq!(hard.len(), 1);
    assert!(hard[0].contains("Context force: 90/100 input tokens"));
    assert!(hard[0].contains(CALL_NEW));
    assert!(reopened.finish_tool("context", json!({}), &ok, false).await.is_empty());
}

#[tokio::test]
async fn window_cost_switch_requires_a_fresh_open_task_and_honors_legacy_hot_state() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, mut turn, reg, finish) = active_window_fixture().await;
    turn.limit = 256_000;
    turn.observe(&json!({"native":"old","request":"m","tokens":100_000})).await.unwrap();
    let prepare = json!({"native":"old"});
    assert_eq!(turn.prepare(&reg, &prepare).await.unwrap()["switch"], false);
    let mut hot = serde_json::to_value(turn.snapshot_hot().await.unwrap()).unwrap();
    assert!(hot.get("hourly").is_none());
    hot["hourly"] = json!(1);
    let _: HotWindowTurn = serde_json::from_value(hot).unwrap();
    let entry =
        json!({"task_id":"task", "title":"Work", "status":"in_progress", "text":"Ready", "next_step":"Verify changes"});
    turn.execute_tool(&reg, "ledger_append", entry).await.unwrap();
    let plan = turn.prepare(&reg, &prepare).await.unwrap();
    assert_eq!(plan["switch"], true);
    assert_eq!(plan["include_images"], false);
    assert!(plan["prompt"].as_str().unwrap().ends_with(HANDOFF_NEXT));
    let event: String = turn
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT payload_json FROM event WHERE type='context.economic_handoff'", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&event).unwrap(),
        json!({"reason":"cheaper_to_rebuild","window_tokens":100000,"prompt_tokens":harness_context::estimate_tokens(plan["prompt"].as_str().unwrap())})
    );
    assert!(!turn.state.lock().await.pending.as_ref().unwrap().forced);
    finish.await;
}

#[tokio::test]
async fn recent_main_window_can_request_another_switch_at_the_force_line() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    // Really switch once, so the next native window is subject to the main-session cooldown.
    let observe = |native, request, tokens| json!({"op":"observe","native":native,"request":request,"tokens":tokens});
    let prepare = |native| json!({"op":"prepare","native":native});
    let commit = |native, plan: &Value| json!({"op":"commit","native":native,"token":plan["token"]});
    turn.control(&reg, observe("old", "r0", 100)).await.unwrap();
    let first = turn.control(&reg, prepare("old")).await.unwrap();
    assert_eq!(first["switch"], true);
    assert_eq!(turn.control(&reg, commit("short", &first)).await.unwrap()["committed"], true);

    turn.control(&reg, observe("short", "r1", 89)).await.unwrap();
    let ledger = json!({"task_id":"task","title":"Work","status":"in_progress",
        "text":"First step done","next_step":"Check the result"});
    assert_eq!(turn.execute_tool(&reg, "ledger_append", ledger.clone()).await.unwrap()["recorded"], true);
    let request = || json!({"action":"new"});
    assert!(turn.execute_tool(&reg, "context", request()).await.unwrap_err().contains("cooldown"));
    turn.control(&reg, observe("short", "r2", 90)).await.unwrap();
    let write = ToolExecResult { applied_file_changes: 1, ..ToolExecResult::ok_readonly("updated") };
    let advice = turn.finish_tool("run_code", json!({}), &write, false).await;
    assert!(advice.iter().any(|line| line.contains(CALL_NEW)));
    assert!(turn.execute_tool(&reg, "context", request()).await.unwrap_err().contains("stale"));
    assert_eq!(turn.execute_tool(&reg, "ledger_append", ledger).await.unwrap()["recorded"], true);
    let status = turn.execute_tool(&reg, "context", json!({"action":"status"})).await.unwrap();
    assert_eq!(status["requests_in_window"], 2);
    assert_eq!(turn.control(&reg, prepare("short")).await.unwrap()["switch"], false);
    assert_eq!(turn.execute_tool(&reg, "context", request()).await.unwrap()["requested"], true);
    let second = turn.control(&reg, prepare("short")).await.unwrap();
    assert_eq!(second["switch"], true);
    assert_eq!(turn.control(&reg, commit("next", &second)).await.unwrap()["committed"], true);

    finish.await;
}

#[tokio::test]
async fn force_asks_for_ledger_once_then_obeys_the_hard_limit() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(true)));
    let (_dir, turn) = fixture();
    let reg = review_registration();
    for (id, tokens, ask) in [("a", 75, false), ("b", 90, true), ("c", 91, false)] {
        turn.observe(&json!({"native":"old","request":id,"tokens":tokens})).await.unwrap();
        let plan = turn.prepare(&reg, &json!({"native":"old"})).await.unwrap();
        assert_eq!(plan["switch"], false);
        assert_eq!(plan["need_ledger"] == true, ask);
    }
    turn.observe(&json!({"native":"old","request":"d","tokens":100})).await.unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap_err(), "No session actor");
}

#[tokio::test]
async fn stalled_child_gets_one_ledger_prompt_then_is_interrupted() {
    let (_dir, mut turn) = fixture();
    let reg = review_registration();
    turn.rollover_budget = Some(12);
    turn.observe(&json!({"native":"old","request":"large","tokens":400})).await.unwrap();
    turn.state.lock().await.window.stalled = 1;
    let prepare = json!({"op":"prepare","native":"old"});
    assert_eq!(turn.control(&reg, prepare.clone()).await.unwrap(), json!({"switch":false,"need_ledger":true}));
    assert!(!turn.budget_exhausted());
    assert_eq!(turn.control(&reg, prepare.clone()).await.unwrap(), json!({"switch":false,"budget_exhausted":true}));
    assert!(turn.budget_message().contains("2 windows in a row"), "{}", turn.budget_message());
    // 有进展的窗口照常换窗 / A progressing window still switches.
    turn.state.lock().await.window.progressed = true;
    assert_eq!(turn.control(&reg, prepare).await.unwrap_err(), "No session actor");
}

#[tokio::test]
async fn economic_handoff_is_off_by_default_and_never_emits_its_event() {
    ECONOMIC_OVERRIDE.with(|c| c.set(Some(false)));
    let (_dir, mut turn, reg, finish) = active_window_fixture().await;
    turn.limit = 256_000;
    turn.observe(&json!({"native":"old","request":"m","tokens":100_000})).await.unwrap();
    let entry =
        json!({"task_id":"task", "title":"Work", "status":"in_progress", "text":"Ready", "next_step":"Verify changes"});
    turn.execute_tool(&reg, "ledger_append", entry).await.unwrap();
    assert_eq!(turn.prepare(&reg, &json!({"native":"old"})).await.unwrap()["switch"], false);
    let n: i64 = turn
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM event WHERE type='context.economic_handoff'", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(n, 0);
    finish.await;
}

#[test]
fn a_variable_works_by_the_name_it_had_for_claude_code_too() {
    let old = |name: &str| (name == "HARNESS_CLAUDE_HANDOFF_LIMIT_TOKENS").then(|| "1000".to_owned());
    assert_eq!(setting_from("HARNESS_HANDOFF_LIMIT_TOKENS", old).as_deref(), Some("1000"));
    let both = |name: &str| Some(if name.contains("CLAUDE") { "1000" } else { "2000" }.to_owned());
    assert_eq!(setting_from("HARNESS_HANDOFF_LIMIT_TOKENS", both).as_deref(), Some("2000"));
    assert_eq!(setting_from("HARNESS_HANDOFF_LIMIT_TOKENS", |_| None), None);
}

#[test]
fn economic_flag_only_accepts_explicit_opt_in() {
    assert!(!economic_flag(None));
    assert!(!economic_flag(Some("0")));
    assert!(!economic_flag(Some("")));
    assert!(economic_flag(Some("1")));
    assert!(economic_flag(Some("true")));
}

#[test]
fn switches_are_not_capped_per_hour() {
    let (_dir, turn) = fixture();
    for i in 0..10 {
        turn.event(SWITCH, json!({"new_native_session": format!("n{i}")})).unwrap();
    }
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    let window = Window { native: "old".into(), ..Window::default() };
    assert_eq!(turn.voluntary(&window, true).unwrap(), None);
}

#[tokio::test]
async fn growth_unlocks_a_batched_window_before_the_request_fallback_and_survives_hot_restore() {
    let (_dir, mut turn) = fixture();
    turn.limit = 256_000;
    turn.cooldown_tokens = 60_000;
    turn.event(SWITCH, json!({"new_native_session":"short"})).unwrap();
    let reg = review_registration();
    let sample = |id, tokens| json!({"native":"short","request":id,"tokens":tokens});
    turn.observe(&sample("first", 14_000)).await.unwrap();
    turn.observe(&sample("first", 90_000)).await.unwrap(); // duplicate ID, not growth
    turn.observe(&sample("second", 73_999)).await.unwrap();
    turn.event("context.bridge_ledger", json!({"native":"short"})).unwrap();
    let status = turn.execute_tool(&reg, "context", json!({"action":"status"})).await.unwrap();
    assert_eq!(status["cooldown_remaining_tokens"], 1);
    assert_eq!(status["cooldown_remaining_requests"], 28);
    let error = turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap_err();
    assert!(error.contains("remaining growth: 1") && error.contains("28 more requests"), "{error}");
    let rejected: String = turn
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT payload_json FROM event WHERE stream_id='s' AND type='context.handoff_rejected'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    let rejected: Value = serde_json::from_str(&rejected).unwrap();
    assert_eq!(rejected["remaining_tokens"], 1);
    assert_eq!(rejected["reason"], "cooldown");
    let saved = serde_json::to_vec(&turn.snapshot_hot().await.unwrap()).unwrap();
    let turn = WindowTurn::restore_hot(serde_json::from_slice(&saved).unwrap(), turn.store, turn.dispatcher);
    turn.observe(&sample("third", 74_000)).await.unwrap();
    let status = turn.execute_tool(&reg, "context", json!({"action":"status"})).await.unwrap();
    assert_eq!(status["cooldown_remaining_tokens"], 0);
    assert_eq!(status["cooldown_remaining_requests"], 0);
    assert_eq!(turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap()["requested"], true);
}

#[test]
fn cooldown_counts_only_net_growth_and_falls_back_for_old_windows() {
    let (_dir, mut turn) = fixture();
    turn.limit = 256_000;
    turn.cooldown_tokens = 60_000;
    let mut window: Window = serde_json::from_value(json!({"native":"legacy","tokens":180_000,"requests":25})).unwrap();
    assert_eq!(turn.cooldown_left(&window, true, true), (None, 5));
    window.opening_tokens = Some(190_000);
    assert_eq!(turn.cooldown_left(&window, true, true), (Some(60_000), 5));
    assert_eq!(turn.cooldown_left(&window, false, true), (Some(0), 0));
    window.opening_tokens = Some(1);
    turn.cooldown_tokens = 0;
    assert_eq!(turn.cooldown_left(&window, true, true), (None, 5));
    window.requests = 30;
    assert_eq!(turn.cooldown_left(&window, true, true), (Some(0), 0));
}

#[tokio::test]
async fn experimental_cost_advice_is_once_at_an_eligible_checkpoint_never_a_switch() {
    let (_dir, mut turn) = fixture();
    turn.limit = 256_000;
    turn.cooldown_tokens = 60_000;
    turn.cost_hint_tokens = 0;
    let mut state = State {
        window: Window {
            native: "new".into(),
            tokens: 120_000,
            opening_tokens: Some(65_000),
            requests: 2,
            ..Window::default()
        },
        ..State::default()
    };
    assert!(turn.cost_advice(&mut state).is_none(), "disabled");
    turn.cost_hint_tokens = 100_000;
    turn.event(SWITCH, json!({"new_native_session":"new"})).unwrap();
    assert!(turn.cost_advice(&mut state).is_none(), "in cooldown");
    state.window.tokens = 240_000;
    assert!(turn.cost_advice(&mut state).is_none(), "force has priority");
    state.window.tokens = 130_000;
    assert!(turn.cost_advice(&mut state).unwrap().contains("130000"));
    assert!(turn.cost_advice(&mut state).is_none(), "already advised");
    assert!(!state.requested && !state.model_requested);
    let reopened = WindowTurn::new(
        "catalog".into(),
        "s".into(),
        "later".into(),
        "claude-bridge".into(),
        turn.store,
        turn.dispatcher,
        Some(256_000),
    )
    .unwrap();
    assert!(reopened.state.lock().await.window.cost_hint_sent);
}

/// After a turn the service counts what the next one begins with. That can be a new window already.
#[tokio::test]
async fn the_count_after_a_turn_is_no_request_of_that_turn() {
    let (_dir, claude) = fixture();
    let client = WindowTurn { catalog: "client".into(), ..api_turn(&claude) };
    client.event("context.usage", json!({"context_tokens":75})).unwrap();
    client.event("context.usage", json!({"context_tokens":5,"settled":true})).unwrap();
    let status = client.execute_tool(&review_registration(), "context", json!({"action":"status"})).await.unwrap();
    assert_eq!((&status["input_tokens"], &status["requests_in_window"]), (&json!(75), &json!(1)));
}

#[tokio::test]
async fn native_and_claude_windows_give_the_same_reminders_once_per_level() {
    let (_dir, mut claude) = fixture();
    claude.run = "r".into();
    let native = api_turn(&claude);
    let ok = ToolExecResult::ok_readonly("x");
    for (request, tokens) in [("a", 50), ("b", 80), ("c", 95)] {
        claude.observe(&json!({"native":"old","request":request,"tokens":tokens})).await.unwrap();
        native.event("context.usage", json!({"context_tokens":tokens})).unwrap();
        for repeat in [1, 0] {
            let strip =
                |lines: Vec<String>| lines.into_iter().filter(|line| !line.starts_with("[#")).collect::<Vec<_>>();
            let a = strip(claude.finish_tool("run_code", json!({}), &ok, false).await);
            let b = strip(native.finish_tool("run_code", json!({}), &ok, false).await);
            assert_eq!(a, b);
            assert_eq!(a.len(), repeat, "{a:?}");
        }
    }
    let need = include_str!("../../../../../../bridge/claude/window-switch.mjs");
    assert!(need.contains(NEED_LEDGER));
}
