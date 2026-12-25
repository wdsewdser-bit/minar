//! The model has asked for a new window: it gets one, or it hears why not, or the turn does not count as done.

use super::*;
use futures_util::FutureExt;

const MESSAGE: &str = "Reproduce the finding with a test first.";
const WAITS: &str = "a message for you has just arrived";

/// One question of the bridge about the window `old`.
fn ask(op: &str, more: Value) -> Value {
    let mut args = json!({"op":op,"native":"old"});
    args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    args
}

async fn request_window(turn: &WindowTurn, reg: &SessionMcpRegistration) {
    turn.observe(&json!({"native":"old","request":"m1","tokens":50})).await.unwrap();
    turn.event("context.bridge_ledger", json!({"native":"old"})).unwrap();
    assert_eq!(turn.execute_tool(reg, "context", json!({"action":"new"})).await.unwrap()["requested"], true);
}

fn events(turn: &WindowTurn, kind: &str) -> Vec<Value> {
    let read = |c: &rusqlite::Connection| {
        let mut q = c.prepare("SELECT payload_json FROM event WHERE stream_id=?1 AND type=?2 ORDER BY seq")?;
        let rows = q.query_map((&turn.session, kind), |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    };
    turn.store.read_with(read).unwrap().iter().map(|text| serde_json::from_str(text).unwrap()).collect()
}

#[tokio::test]
async fn a_message_on_its_way_is_read_in_the_old_window_and_known_in_the_next_one() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    request_window(&turn, &reg).await;
    let waits = ask("prepare", json!({"messages":[MESSAGE],"message_waits":true}));
    let answer = turn.control(&reg, waits).await.unwrap();
    assert_eq!(answer["switch"], false, "{answer}");
    assert!(answer["switch_rejected"].as_str().unwrap().contains(WAITS), "{answer}");
    let has_read = || ask("prepare", json!({"messages":[MESSAGE],"message_waits":false}));
    assert_eq!(turn.control(&reg, has_read()).await.unwrap(), json!({"switch":false}), "it was refused, and knows");
    request_window(&turn, &reg).await;
    let plan = turn.control(&reg, has_read()).await.unwrap();
    assert!(plan["prompt"].as_str().unwrap().contains(MESSAGE), "{plan}");
    finish.await;
}

#[tokio::test]
async fn a_message_on_its_way_is_read_before_a_child_without_windows_is_stopped() {
    let (_dir, mut turn) = fixture();
    let reg = review_registration();
    turn.rollover_budget = Some(0);
    turn.observe(&json!({"native":"old","request":"m1","tokens":95})).await.unwrap();
    let answer = turn.control(&reg, ask("prepare", json!({"message_waits":true}))).await.unwrap();
    assert_eq!(answer, json!({"switch":false,"reason":WAITS}));
    assert!(!turn.budget_exhausted());
    assert_eq!(turn.control(&reg, ask("prepare", json!({}))).await.unwrap()["budget_exhausted"], true);
}

#[tokio::test]
async fn a_window_given_up_for_a_message_does_not_count_as_a_failed_one() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    request_window(&turn, &reg).await;
    assert_eq!(turn.control(&reg, ask("prepare", json!({}))).await.unwrap()["switch"], true);
    let given_up = json!({"message":"a message arrived","message_waits":true,"continuing_old_window":true});
    let answer = turn.control(&reg, ask("failed", given_up)).await.unwrap();
    assert!(answer["switch_rejected"].as_str().unwrap().contains(WAITS), "{answer}");
    assert_eq!(events(&turn, "context.bridge_handoff_failed"), Vec::<Value>::new());
    // Without new progress a failed switch could not be asked for again.
    request_window(&turn, &reg).await;
    assert_eq!(turn.control(&reg, ask("prepare", json!({}))).await.unwrap()["switch"], true);
    finish.await;
}

#[tokio::test]
async fn the_model_hears_that_its_window_could_not_be_planned() {
    let (_dir, turn, mut reg, finish) = active_window_fixture().await;
    let failed = |message| ask("failed", json!({"message":message,"continuing_old_window":true}));
    // The bridge waits no longer, and that also ends the work on its question.
    request_window(&turn, &reg).await;
    assert!(turn.control(&reg, ask("prepare", json!({}))).now_or_never().is_none());
    let answer = turn.control(&reg, failed("timeout")).await.unwrap();
    assert!(answer["switch_rejected"].as_str().unwrap().contains("timeout"), "{answer}");

    request_window(&turn, &reg).await;
    reg.actor = None;
    let error = turn.control(&reg, ask("prepare", json!({}))).await.unwrap_err();
    let answer = turn.control(&reg, failed(&error)).await.unwrap();
    assert!(answer["switch_rejected"].as_str().unwrap().contains("No session actor"), "{answer}");
    assert_eq!(turn.control(&reg, failed(&error)).await.unwrap(), json!({"ok":true}), "it is told once");
    finish.await;
}

#[tokio::test]
async fn a_plan_that_never_reached_the_bridge_is_made_again_for_the_next_batch() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    request_window(&turn, &reg).await;
    let lost = turn.control(&reg, ask("prepare", json!({}))).await.unwrap();
    let plan = turn.control(&reg, ask("prepare", json!({}))).await.unwrap();
    assert_eq!(plan["switch"], true, "{plan}");
    assert_ne!(plan["token"], lost["token"]);
    finish.await;
}

#[tokio::test]
async fn a_turn_that_ends_with_an_open_request_goes_on_in_the_new_window() {
    let (_dir, turn, reg, finish) = active_window_fixture().await;
    request_window(&turn, &reg).await;
    let plan = turn.control(&reg, ask("complete", json!({"normal":true}))).await.unwrap();
    assert_eq!(plan["switch"], true, "{plan}");
    let commit = json!({"op":"commit","native":"new","token":plan["token"]});
    assert_eq!(turn.control(&reg, commit).await.unwrap()["committed"], true);
    let end = json!({"op":"complete","native":"new","normal":true});
    assert_eq!(turn.control(&reg, end).await.unwrap(), json!({"ok":true}));
    finish.await;
}

#[tokio::test]
async fn a_message_that_keeps_the_window_after_the_turn_does_not_answer_the_request() {
    let (_dir, mut turn, reg, finish) = active_window_fixture().await;
    turn.rollover_budget = Some(4);
    request_window(&turn, &reg).await;
    assert_eq!(turn.control(&reg, ask("complete", json!({"normal":true}))).await.unwrap()["switch"], true);
    // The model has ended its turn, so nobody can tell it to ask again.
    let given_up = json!({"message":"a message arrived","message_waits":true,"continuing_old_window":false});
    assert_eq!(turn.control(&reg, ask("failed", given_up)).await.unwrap(), json!({"ok":true}));
    assert!(turn.unfinished().await.is_some());
    finish.await;
}

#[tokio::test]
async fn a_child_that_ends_without_the_window_it_asked_for_is_not_done() {
    let reg = review_registration();
    // The bridge of an older release does not name its window. A lost question leaves the request as it was.
    let old_bridge = json!({"op":"complete","normal":true});
    for end in [Some(ask("complete", json!({"normal":true}))), Some(old_bridge), None] {
        let (_dir, mut turn) = fixture();
        turn.rollover_budget = Some(4);
        assert_eq!(turn.unfinished().await, None);
        request_window(&turn, &reg).await;
        if let Some(end) = end {
            assert_eq!(turn.control(&reg, end).await.unwrap(), json!({"ok":true}));
        }
        let reason = turn.unfinished().await.expect("the parent has to hear of it");
        assert!(reason.starts_with(harness_runtime::rollover::ROLLOVER_PAUSE_PREFIX), "{reason}");
        assert_eq!(events(&turn, "context.bridge_handoff_failed"), Vec::<Value>::new());
    }
}

#[tokio::test]
async fn a_failed_ledger_write_does_not_hide_that_nobody_decided_about_the_request() {
    let (_dir, mut turn) = fixture();
    turn.rollover_budget = Some(4);
    let reg = review_registration();
    request_window(&turn, &reg).await;
    turn.execute_tool(&reg, "ledger_append", json!({})).await.unwrap_err();
    // The bridge did not ask at the end of that batch, and the model has answered already.
    turn.observe(&json!({"native":"old","request":"m2","tokens":60})).await.unwrap();
    assert!(turn.unfinished().await.is_some());
}

#[tokio::test]
async fn a_main_session_shows_why_the_window_it_asked_for_never_came() {
    let reg = review_registration();
    let old_bridge = json!({"op":"complete","normal":true});
    for (end, why) in [(ask("complete", json!({"normal":true})), "No session actor"), (old_bridge, "older release")] {
        let (_dir, turn) = fixture();
        request_window(&turn, &reg).await;
        assert_eq!(turn.control(&reg, end).await.unwrap(), json!({"ok":true}));
        let shown = events(&turn, "context.bridge_handoff_failed");
        assert_eq!(shown.len(), 1);
        assert!(shown[0]["message"].as_str().unwrap().contains(why), "{shown:?}");
        assert_eq!(turn.unfinished().await, None);
    }
}

#[tokio::test]
async fn a_message_of_the_user_that_ends_the_turn_takes_the_request_back() {
    let (_dir, turn) = fixture();
    let reg = review_registration();
    request_window(&turn, &reg).await;
    let stopped = ask("complete", json!({"normal":false,"at_batch":true}));
    assert_eq!(turn.control(&reg, stopped).await.unwrap(), json!({"ok":true}));
    assert_eq!(events(&turn, "context.bridge_handoff_cancelled").len(), 1);
    assert_eq!(turn.control(&reg, ask("complete", json!({"normal":true}))).await.unwrap(), json!({"ok":true}));
    assert_eq!(events(&turn, "context.bridge_handoff_failed"), Vec::<Value>::new());
}

#[test]
fn the_next_window_gets_the_newest_messages_behind_the_request() {
    let with = |messages: Value| with_messages("The request.".into(), &messages);
    assert_eq!(with(Value::Null), "The request.");
    assert_eq!(with(json!([])), "The request.");
    let both = with(json!(["first", "second"]));
    assert!(both.starts_with("The request.\n\n[") && both.ends_with("]\nfirst\n\nsecond"), "{both}");
    assert!(!both.contains("left out"));
    let long = "字".repeat(MESSAGE_BYTES / 3);
    let fits = with(json!(["older", long]));
    assert!(fits.ends_with(&long) && fits.contains("Older ones are left out") && !fits.contains("older"), "{fits}");
    let cut = with(json!(["older", long.clone() + "字"]));
    assert!(cut.ends_with("字\n[… cut here …]") && cut.len() < long.len() + 300, "{cut}");
}
