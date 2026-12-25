//! The turn that goes on by itself after a window with a high context.

use super::*;
use crate::bridge_mcp::window::auto_wake::{allows_automatic_handoff, AutoHandoff, AUTO_WAKE_MAX_DEPTH};

#[tokio::test]
async fn automatic_handoff_requires_an_unambiguous_normal_end_and_latest_actionable_ledger() {
    use harness_types::events::RunStatus;
    let (_dir, turn) = fixture();
    let turn = turn.with_route("test".into(), "model".into(), None);
    turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    let check = |status, text| turn.plan_auto_handoff("r", "inp", status, text);
    turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "not finished");
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "no ledger");
    record_auto_ledger(&turn, "first", "in_progress", "Run tests");
    record_auto_ledger(&turn, "done", "done", "Stale follow-up");
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "latest ledger is done");
    record_auto_ledger(&turn, "empty", "in_progress", " \t\n");
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "no next_step");
    record_auto_ledger(&turn, "resume", "in_progress", "Run tests");
    turn.control(&review_registration(), json!({"op":"complete","normal":false})).await.unwrap();
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "no normal native end");
    turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
    for status in [RunStatus::Cancelled, RunStatus::Failed, RunStatus::Uncertain] {
        assert!(check(status, "可以在这里换窗").await.unwrap().is_none(), "{status:?}");
    }
    assert!(check(RunStatus::Succeeded, "要不要继续？").await.unwrap().is_none());
    turn.event("permission.requested", json!({"permission_id":"awaiting"})).unwrap();
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "unresolved approval");
    turn.event("permission.resolved", json!({"permission_id":"awaiting"})).unwrap();
    turn.store
        .write_with(|tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES ('job_wake_paused:s','true')", [])?;
            Ok(())
        })
        .unwrap();
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "provider wake pause");
    turn.store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM meta WHERE key='job_wake_paused:s'", [])?;
            Ok(())
        })
        .unwrap();
    turn.observe(&json!({"native":"old","request":"small","tokens":10})).await.unwrap();
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "below hint");
    turn.observe(&json!({"native":"old","request":"large","tokens":75})).await.unwrap();
    let wake = check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().expect("eligible");
    assert!(wake.enqueue(&turn.store, "s").unwrap());
    assert!(!wake.enqueue(&turn.store, "s").unwrap(), "only one wake per native window");
    assert!(check(RunStatus::Succeeded, "可以在这里换窗").await.unwrap().is_none(), "no repeated plan");
}

#[tokio::test]
async fn completed_turn_auto_wake_still_observes_cooldown_at_the_force_line() {
    use harness_types::events::RunStatus;
    for (requests, eligible) in [(2, false), (30, true)] {
        let (_dir, turn) = fixture();
        let turn = turn.with_route("test".into(), "model".into(), None);
        // The earlier switch must belong to another run: the wake has an independent same-run veto.
        commit_event(
            &turn.dispatcher,
            &turn.session,
            SWITCH,
            Some("earlier"),
            json!({"old_native_session":"previous","new_native_session":"old"}),
            None,
            1,
        )
        .unwrap();
        turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
        for n in 1..=requests {
            turn.observe(&json!({"native":"old","request":n.to_string(),"tokens":90})).await.unwrap();
        }
        record_auto_ledger(&turn, "next", "in_progress", "Run tests");
        turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
        turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
        let wake = turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, "可以在这里换窗").await.unwrap();
        assert_eq!(wake.is_some(), eligible, "{requests} requests");
    }
}

#[tokio::test]
async fn automatic_handoff_allows_only_durable_bridge_background_jobs() {
    use harness_types::events::RunStatus;
    let (_dir, turn) = fixture();
    let turn = turn.with_route("test".into(), "model".into(), None);
    turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    record_auto_ledger(&turn, "next", "in_progress", "Run tests");
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
    let plan = || turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, "可以在这里换窗");
    turn.store.write_with(|tx, _| {
        tx.execute("INSERT INTO job(id,session_id,kind,state,spec_json,created_at_ms,updated_at_ms) VALUES ('bg','s','exec','running','{}',1,1)", [])?;
        Ok(())
    }).unwrap();
    assert!(plan().await.unwrap().is_none());
    turn.store
        .write_with(|tx, _| {
            tx.execute("UPDATE job SET spec_json=?1 WHERE id='bg'", [json!({"bridge_background":true}).to_string()])?;
            Ok(())
        })
        .unwrap();
    assert!(plan().await.unwrap().is_some());
}

#[tokio::test]
async fn automatic_handoff_is_cancelled_by_new_user_input_and_skips_model_requested_switch() {
    use harness_types::events::RunStatus;
    let (_dir, turn) = fixture();
    let turn = turn.with_route("test".into(), "model".into(), None);
    turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    record_auto_ledger(&turn, "next", "in_progress", "Run tests");
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
    let plan = || turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, "可以在这里换窗");
    let wake = plan().await.unwrap().expect("eligible before any switch or new input");
    turn.execute_tool(&review_registration(), "context", json!({"action":"new"})).await.unwrap();
    assert!(plan().await.unwrap().is_none(), "model already requested new");
    turn.state.lock().await.model_requested = false;
    turn.event("input.enqueued", json!({"input_id":"user-new","role":"user"})).unwrap();
    assert!(!wake.enqueue(&turn.store, "s").unwrap(), "new user input cancels pending wake");
    assert!(plan().await.unwrap().is_none());
}

#[test]
fn automatic_handoff_close_distinguishes_waiting_from_leaving_the_switch_to_the_user() {
    for text in [
        "要不要继续",
        "请确认",
        "你决定",
        "你选 A 还是 B",
        "等待用户输入",
        "下一步：待确认",
        "可以在这里换窗吗？",
        "请确认能否换窗。可以在这里换窗。",
        "下一步：等待你的回复。",
        "Should I continue",
        "Please confirm",
        "You decide.",
        "Please choose A or B",
        "I'm waiting for your reply.",
        "You can switch windows here, if you'd like.",
        "Which option",
        "Could you review. You can switch windows here.",
        "下一步：未定。",
        "下一步：",
        "Next step: unknown.",
        "Next step:",
        "I updated the ledger but haven't decided what to do.",
        "Status unchanged.",
        "",
        "完成。",
        "任务已完成。可以在这里换窗。",
        "All done. You can switch windows here.",
    ] {
        assert!(!allows_automatic_handoff(text), "{text}");
    }
    for text in [
        "可以在这里换窗",
        "我已写入账本，可以在这里换窗。",
        "准备完成。现在可以换窗。",
        "请换窗。",
        "已记录台账。下一步：运行测试。",
        "You can switch windows here.",
        "I recorded the progress. You can switch to a new context window.",
        "The next step is running tests.",
    ] {
        assert!(allows_automatic_handoff(text), "{text}");
    }
}

#[tokio::test]
async fn stale_request_does_not_disable_the_later_after_turn_wake() {
    let (_dir, turn) = fixture();
    let turn = turn.with_route("test".into(), "model".into(), None);
    let reg = review_registration();
    turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    assert!(turn.execute_tool(&reg, "context", json!({"action":"new"})).await.unwrap_err().contains("stale"));
    record_auto_ledger(&turn, "next", "in_progress", "Run tests");
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    turn.control(&reg, json!({"op":"complete","normal":true})).await.unwrap();
    assert!(turn
        .plan_auto_handoff("r", "inp", harness_types::events::RunStatus::Succeeded, "可以在这里换窗")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn continue_after_turn_is_armed_only_when_the_turn_end_would_honor_it() {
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
    let _done = actor.submit_turn_channel(TurnRequest::new("Keep working")).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), ready).await.expect("fake turn started");
    turn.run = backend.recorded_requests()[0].run_id.to_string();
    let mut reg = review_registration();
    reg.actor = Some(actor.downgrade());
    let ledger = |step: &str| {
        json!({"task_id":"task","title":"Work","status":"in_progress",
        "text":"A real checkpoint","next_step":step,"continue_after_turn":true})
    };

    // 27% of the window: the turn end would drop the wake, so it must not be promised.
    turn.observe(&json!({"native":"old","request":"m1","tokens":27})).await.unwrap();
    let low = turn.execute_tool(&reg, "ledger_append", ledger("Run wave 10")).await.unwrap();
    assert_eq!(low["recorded"], true);
    assert_eq!(low["continue_after_turn_requested"], false);
    assert!(low["continue_after_turn_note"].as_str().unwrap().contains("Keep working on next_step"));
    assert!(!turn.state.lock().await.continue_after_turn);

    // High context: still armed and promised.
    turn.observe(&json!({"native":"old","request":"m2","tokens":75})).await.unwrap();
    let high = turn.execute_tool(&reg, "ledger_append", ledger("Run wave 11")).await.unwrap();
    assert_eq!(high["continue_after_turn_requested"], true);
    assert!(high.get("continue_after_turn_note").is_none());
    assert!(turn.state.lock().await.continue_after_turn);
    release.notify_waiters();
}

#[tokio::test]
async fn explicit_checkpoint_never_overrides_a_decision_pause_or_no_progress() {
    use harness_types::events::RunStatus;
    let (_dir, turn) = fixture();
    let mut turn = turn.with_route("test".into(), "model".into(), None);
    turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
    record_auto_ledger(&turn, "next", "in_progress", "Run tests");
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    turn.state.lock().await.continue_after_turn = true;
    for text in ["请确认后续计划。", "Waiting for approval.", "Done?", "", "不要继续。"] {
        assert!(turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, text).await.unwrap().is_none());
    }
    let mut wake = turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, "Tests prepared.").await.unwrap().unwrap();
    assert_eq!(wake.depth, 1);
    wake.native = "earlier".into();
    turn.after_turn = Some(wake);
    assert!(turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, "Tests prepared.").await.unwrap().is_none());
    turn.after_turn.as_mut().unwrap().depth = AUTO_WAKE_MAX_DEPTH;
    assert!(turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, "Tests prepared.").await.unwrap().is_none());
}

/// A turn over an API that has ended with a high context and asks for another one. `wake` is what it was started for.
async fn ended_api_turn(claude: &mut WindowTurn, run: &str, wake: Option<AutoHandoff>) -> WindowTurn {
    claude.run = run.into();
    let turn = api_turn(claude).with_route("test".into(), "model".into(), wake);
    turn.event("input.enqueued", json!({"input_id":run})).unwrap();
    turn.event("context.usage", json!({"context_tokens":75})).unwrap();
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    let mut state = turn.state.lock().await;
    state.continue_after_turn = true;
    state.window.requests = turn.cooldown;
    drop(state);
    turn
}

async fn goes_on(turn: &WindowTurn) -> Option<AutoHandoff> {
    use harness_types::events::RunStatus;
    turn.plan_auto_handoff(&turn.run, &turn.run, RunStatus::Succeeded, "Half of it is done.").await.unwrap()
}

/// The actor opens these windows. No bridge reports a switch in them.
#[tokio::test]
async fn a_continuation_over_an_api_goes_on_only_after_a_new_step_and_three_times_at_most() {
    let (_dir, mut claude) = fixture();
    let first = ended_api_turn(&mut claude, "first", None).await;
    record_auto_ledger(&first, "one", "in_progress", "Run tests");
    let mut wake = goes_on(&first).await.expect("the user has started this turn");
    assert!(wake.by_actor);

    for (run, depth) in [("second", 2), ("third", AUTO_WAKE_MAX_DEPTH)] {
        let turn = ended_api_turn(&mut claude, run, Some(wake.clone())).await;
        let record = |id: &str, step: &str| record_auto_ledger(&turn, &format!("{run} {id}"), "in_progress", step);
        turn.event(ACTION, json!({"is_error":false})).unwrap();
        record("same", if depth == 2 { "Run tests" } else { "Work after second" });
        assert!(goes_on(&turn).await.is_none(), "{run}: the same step again");

        let turn = ended_api_turn(&mut claude, &format!("{run} again"), Some(wake.clone())).await;
        let record =
            |id: &str| record_auto_ledger(&turn, &format!("{run} {id}"), "in_progress", &format!("Work after {run}"));
        record("idle");
        assert!(goes_on(&turn).await.is_none(), "{run}: it has done nothing");
        turn.event(ACTION, json!({"is_error":true})).unwrap();
        record("failed");
        assert!(goes_on(&turn).await.is_none(), "{run}: its only action has failed");
        turn.event(ACTION, json!({"is_error":false})).unwrap();
        record("done");
        turn.state.lock().await.window.requests = 1;
        assert!(goes_on(&turn).await.is_none(), "{run}: the window is as good as new");
        turn.state.lock().await.window.requests = turn.cooldown;
        wake = goes_on(&turn).await.expect("a new step after an action");
        assert_eq!((wake.depth, wake.by_actor), (depth, true));
    }

    let last = ended_api_turn(&mut claude, "last", Some(wake)).await;
    last.event(ACTION, json!({"is_error":false})).unwrap();
    record_auto_ledger(&last, "last", "in_progress", "Work without an end");
    assert!(goes_on(&last).await.is_none(), "the user has to look at it");
}

/// A progress report may say "confirmed", "blocked" or "whether"; only a close that asks the user stops it.
#[tokio::test]
async fn an_explicit_continuation_stops_only_for_a_question_and_says_so() {
    use harness_types::events::RunStatus;
    let (_dir, turn) = fixture();
    let turn = turn.with_route("test".into(), "model".into(), None);
    turn.event("input.enqueued", json!({"input_id":"inp"})).unwrap();
    turn.observe(&json!({"native":"old","request":"m","tokens":75})).await.unwrap();
    turn.control(&review_registration(), json!({"op":"complete","normal":true})).await.unwrap();
    record_auto_ledger(&turn, "next", "in_progress", "Run tests");
    turn.event("run.finished", json!({"status":"succeeded","reason":"succeeded"})).unwrap();
    let plan = |text| turn.plan_auto_handoff("r", "inp", RunStatus::Succeeded, text);
    let progress = "The log confirms the retry path; the second case is no longer blocked.";
    assert!(plan(progress).await.unwrap().is_none(), "nobody asked to continue");
    assert!(turn.skipped_continuation(progress).await.is_none());
    turn.state.lock().await.continue_after_turn = true;
    for text in [
        progress,
        "已确认是否会超时：不会。下一步在新窗口里验证能否恢复。",
        "为什么会失败？\n\n端口被旧网关占着。第一步任务已完成，接着改端口。",
        "Fixed `a ? b : c` and https://example.test/x?y=1, maybe one more case left.",
        "```\nContinue? [y/N]\n```\n安装脚本已改好，等待时间也缩短了。",
    ] {
        assert!(plan(text).await.unwrap().is_some(), "{text}");
    }
    for text in [
        "两种做法都行。你想用哪一种？",
        "用哪个方案？\n\n- A：快\n- B：稳",
        "**要我接着合并吗**",
        "改完了。\n\n请确认后续计划。",
        "Both are ready. Let me know which one to keep.",
        "没有权限，无法继续。",
    ] {
        assert!(plan(text).await.unwrap().is_none(), "{text}");
        assert!(turn.skipped_continuation(text).await.unwrap().contains("waiting for you"), "{text}");
    }
}
