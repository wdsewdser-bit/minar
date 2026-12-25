//! Messages between a session and its children, and stopping them. An AGY child is covered in `agy_tests/children.rs`.

use super::*;
use crate::runtime_bridge::quota_automation::child::tests::Running;
use crate::runtime_bridge::subagent::ask::ASKED;
use crate::runtime_bridge::subagent::control::{FROM_PARENT, SEND_ANSWER_AFTER};
use crate::runtime_bridge::subagent::message::unread_note;

const MESSAGE: &str = "Look at b.rs too";
pub(super) const QUESTION: &str = "Is a.rs or b.rs the right one?";

pub(super) fn send_to(names: &[&str]) -> Value {
    json!({"action":"send", "names":names, "task":MESSAGE})
}

pub(super) fn answer(result: &ToolExecResult) -> Value {
    assert!(!result.is_error, "{}", result.output);
    serde_json::from_str(&result.output).unwrap()
}

/// Both sessions show the message once, with this end.
fn both_show(f: &Fixture, parent: &str, child: &str, state: &str) -> Value {
    let [in_parent, in_child] = [parent, child].map(|sid| f.events(sid, "subagent.message"));
    assert_eq!(in_parent, in_child);
    let [message] = &in_parent[..] else { panic!("{in_parent:?}") };
    let expected = json!([MESSAGE, state, "to_child", child, "scan"]);
    assert_eq!(json!(["text", "state", "direction", "child_id", "child_name"].map(|key| &message[key])), expected);
    assert!(message["call_id"].is_string(), "the page finds the card of the call by it: {message}");
    message.clone()
}

pub(super) fn requests(provider: &RecordingSubagentProvider, sid: &str) -> Vec<PreparedRequest> {
    provider.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str() == sid).cloned().collect()
}

pub(super) fn asks(input: Value) -> Vec<ModelEvent> {
    tool_call_events("ask", "ask_parent", input)
}

pub(super) fn says(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::TextDelta { text: text.into() }]
}

/// The end of a step that another one follows.
fn reads_a_file() -> Vec<ModelEvent> {
    tool_call_events("child-read", "read", json!({"path":"missing.txt", "rationale":"look at a file"}))
}

/// Dispatches a background child named `name`.
pub(super) async fn dispatch(f: &Fixture, sid: &str, name: &str) -> String {
    let earlier = f.events(sid, "subagent.started").len();
    let dispatched = f.subagent(sid, json!({"name":name, "task":name, "context":"fresh"})).await;
    assert!(!dispatched.is_error, "{}", dispatched.output);
    let started = || f.events(sid, "subagent.started").get(earlier)?["child_id"].as_str().map(str::to_owned);
    f.until("the start of the child", started).await
}

/// The child counts as running until its run is taken off the list, a moment after its report.
pub(super) async fn run_ends(f: &Fixture, child: &str) {
    let over = || !f.service.registry.subagent_runs.lock().unwrap().contains_key(child);
    f.until("the end of the run of the child", over).await;
}

/// The child "scan" in its first step, which ends with `events` as soon as the gate opens.
async fn child_in_a_step(
    f: &Fixture,
    provider: &RecordingSubagentProvider,
    sid: &str,
    events: Vec<ModelEvent>,
) -> (String, Arc<tokio::sync::Notify>) {
    let gate = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(gate.clone(), events));
    let child = dispatch(f, sid, "scan").await;
    f.until("the first request of the child", || !requests(provider, &child).is_empty()).await;
    (child, gate)
}

pub(super) async fn active_checkpoint(f: &Fixture, sid: &str) -> Value {
    let handle = f.service.ensure_session(sid).unwrap();
    json!(handle.context_snapshot().await.unwrap().active_checkpoint_id.unwrap())
}

/// Takes back everything that came after `checkpoint`, except for files.
pub(super) async fn revert_to(f: &Fixture, sid: &str, checkpoint: &Value) {
    f.at_rest(sid).await;
    let seq = f.seq(sid);
    let revert = json!({
        "session_id":sid, "expected_seq":seq, "target_checkpoint_id":checkpoint, "mode":"context_only"
    });
    let revert = command(&format!("revert-at-{seq}"), revert);
    f.service.session_context_mutate(&f.admin, "session.revert", revert).await.unwrap();
}

/// Lets the time pass after which `send` answers, although the message still waits behind the step.
async fn an_answer_is_due(f: &Fixture, child: &str) {
    input_is_queued(f, child).await;
    tokio::time::pause();
    tokio::time::advance(SEND_ANSWER_AFTER).await;
    tokio::time::resume();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_running_claude_child_is_an_input_of_its_own() {
    let run = Running::start().await;
    // Named twice, it hears the message once.
    let sent = answer(&run.f.subagent(&run.parent, send_to(&["SCAN", &run.child])).await);
    assert_eq!(sent, json!({"items":[{"name":"scan", "child_id":run.child, "state":"delivered"}]}));
    let steers = run.steers();
    assert_eq!(steers.len(), 1);
    assert_eq!(steers[0]["content"], format!("{FROM_PARENT}\n\n{MESSAGE}"));
    both_show(&run.f, &run.parent, &run.child, "delivered");
    run.f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_a_claude_child_cannot_take_is_answered_with_the_reason() {
    let run = Running::start().await;
    std::fs::write(run.path("refuse-steer"), b"").unwrap();
    let sent = answer(&run.f.subagent(&run.parent, send_to(&["scan"])).await);
    let item = &sent["items"][0];
    assert_eq!(item["state"], "failed");
    assert!(item["note"].as_str().unwrap().contains("Context window is switching"), "{item}");
    assert_eq!(both_show(&run.f, &run.parent, &run.child, "failed")["reason"], item["note"]);
    assert!(notice(&run.f, &run.parent, "not_delivered").is_none(), "the caller knows already");
    run.f.shutdown().await;
}

/// The message waits behind the running step and then joins the next request as a message of its own.
#[harness_fixture_test::test]
async fn a_message_to_a_running_native_child_joins_its_next_request() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let old = dispatch(&f, &sid, "old").await;
    run_ends(&f, &old).await;
    let (child, gate) = child_in_a_step(&f, &provider, &sid, reads_a_file()).await;
    let step_ends = async {
        input_is_queued(&f, &child).await;
        gate.notify_one();
    };
    let (sent, ()) = tokio::join!(f.subagent(&sid, send_to(&["scan", "old"])), step_ends);
    let sent = answer(&sent);
    assert_eq!(sent["items"][0], json!({"name":"scan", "child_id":child, "state":"delivered"}));
    assert_eq!(json!([sent["items"][1]["name"], sent["items"][1]["state"]]), json!(["old", "ended"]));
    both_show(&f, &sid, &child, "delivered");
    let requests = requests(&provider, &child);
    let [before, after] = &requests[..] else { panic!("{} requests", requests.len()) };
    assert_eq!((&after.system_layers, &after.tools_schema), (&before.system_layers, &before.tools_schema));
    let last = after.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    let expected = format!("{FROM_PARENT}\n\n{MESSAGE}");
    assert!(matches!(&last.blocks[..], [Block::Text { text }] if *text == expected), "{last:?}");
    f.shutdown().await;
}

/// A step can take as long as a build: the answer does not wait for it, and a notice follows when the child ends first.
#[harness_fixture_test::test]
async fn a_message_that_a_child_never_read_comes_back_to_the_parent() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let (child, gate) = child_in_a_step(&f, &provider, &sid, says("done")).await;
    let (sent, ()) = tokio::join!(f.subagent(&sid, send_to(&["scan"])), an_answer_is_due(&f, &child));
    assert_eq!(answer(&sent)["items"][0]["state"], "queued");
    assert!(f.events(&sid, "subagent.message").is_empty(), "nobody knows yet what becomes of it");
    gate.notify_one();
    let card = f.until("the notice about the message", || notice(&f, &sid, "not_delivered")).await;
    let about = ["job_kind", "child_id", "output"].map(|key| &card["notification"][key]);
    assert_eq!(json!(about), json!(["subagent_message", child, MESSAGE]));
    both_show(&f, &sid, &child, "ended");
    let returned = |request: &PreparedRequest| {
        let text = format!("{:?}", request.messages);
        text.contains(MESSAGE) && text.contains("it ended first")
    };
    f.until("the turn of the parent", || requests(&provider, &sid).iter().any(returned)).await;
    f.shutdown().await;
}

/// A revert ends the children of the turns that it takes back. What becomes of a message to one of them is no change
/// that stops the revert, and no news for a session that has forgotten the message.
#[harness_fixture_test::test]
async fn a_revert_takes_back_a_message_that_still_waits() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(says("anchor"));
    send(&f, &sid, "anchor-turn").await;
    f.finalized(&sid).await;
    let checkpoint = active_checkpoint(&f, &sid).await;
    let (child, _gate) = child_in_a_step(&f, &provider, &sid, reads_a_file()).await;
    provider.push_low(tool_call_events("tell", "subagent", send_to(&["scan"])));
    provider.push_low(says("told"));
    send(&f, &sid, "tell-turn").await;
    an_answer_is_due(&f, &child).await;
    f.runs_finish(&sid, 2).await;
    revert_to(&f, &sid, &checkpoint).await;
    both_show(&f, &sid, &child, "ended");
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert!(notice(&f, &sid, "not_delivered").is_none());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn stop_ends_a_running_child_and_returns_what_it_has() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let stop = json!({"action":"stop", "names":["scan"]});
    let gate = Arc::new(tokio::sync::Notify::new());
    provider.push_low(tool_call_events("go", "subagent", json!({"name":"scan", "task":"scan", "context":"fresh"})));
    let stops = ScriptAction::Wait(gate.clone(), tool_call_events("stop", "subagent", stop.clone()));
    provider.low_scripts.lock().unwrap().push_back(stops);
    provider.push_low(tool_call_events("stop-again", "subagent", stop));
    provider.push_low(says("PARENT_DONE"));
    provider.push_med([says("The bug is in a.rs."), reads_a_file()].concat());
    provider.push_med_hang(Arc::new(AtomicBool::new(false)));
    send(&f, &sid, "stop-turn").await;
    let at_work = || {
        let child = f.events(&sid, "subagent.started").first()?["child_id"].as_str()?.to_owned();
        (requests(&provider, &child).len() == 2).then_some(())
    };
    f.until("the second step of the child", at_work).await;
    gate.notify_one();
    assert_eq!(f.finalized(&sid).await["text"], "PARENT_DONE");
    let last = requests(&provider, &sid).pop().unwrap();
    assert!(has_tool_result(&last, "stop", "The bug is in a.rs.", false), "{:?}", last.messages);
    let nothing_left = r#"{"items":[],"not_running":["scan"],"timed_out":false}"#;
    assert!(has_tool_result(&last, "stop-again", nothing_left, false), "{:?}", last.messages);
    let cards = f.events(&sid, "tool.state");
    let card = |call: &str, state: &str| {
        let shown = cards.iter().find(|card| card["call_id"] == call && card["state"] == state);
        shown.unwrap_or_else(|| panic!("no card {call} {state}: {cards:?}"))
    };
    assert_eq!(card("stop", "running")["arguments"], json!({"action":"stop", "names":["scan"], "text":null}));
    let stopped = &card("stop", "completed")["children"][0];
    assert_eq!(json!([stopped["name"], stopped["state"]]), json!(["scan", "interrupted"]));
    assert_eq!(card("stop-again", "completed")["children"], json!([{"name":"scan", "state":"not_running"}]));
    let ended: Vec<_> = f.events(&sid, "subagent.failed").iter().map(|e| e["state"].clone()).collect();
    assert_eq!(ended, ["cancelled"]);
    // The answer was the report, so no notice wakes the parent for it.
    assert!(f.service.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    let inputs = f.events(&sid, "input.enqueued");
    assert!(inputs.iter().all(|input| input["role"] != "system_notification"), "{inputs:?}");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_message_to_a_child_that_has_ended_starts_its_next_run() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let child = dispatch(&f, &sid, "scan").await;
    run_ends(&f, &child).await;
    let sent = f.subagent(&sid, send_to(&["scan"])).await;
    assert!(!sent.is_error && sent.output.contains(&child), "{}", sent.output);
    f.until("the end of its second run", || f.events(&sid, "subagent.completed").len() == 2).await;
    let last = requests(&provider, &child).pop().unwrap();
    assert!(format!("{:?}", last.messages.last()).contains(MESSAGE), "{:?}", last.messages);
    assert!(f.events(&sid, "subagent.message").is_empty(), "it is the task of a run and no interjection");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn send_and_stop_say_what_is_missing() {
    let (f, _, sid) = setup_tiered_fixture("auto_approve").await;
    for (input, reason) in [
        (json!({"action":"send", "task":MESSAGE}), "in 'names'"),
        (json!({"action":"send", "names":["scan"]}), "in 'task'"),
        (json!({"action":"send", "names":["scan"], "task":" "}), "in 'task'"),
        (send_to(&["scan"]), "unknown child scan"),
        (json!({"action":"stop"}), "in 'names'"),
        (json!({"action":"stop", "names":["scan"]}), "unknown child scan"),
        (json!({"action":"pause", "names":["scan"]}), "must be list, wait, send or stop"),
    ] {
        let result = f.subagent(&sid, input.clone()).await;
        assert!(result.is_error && result.output.contains(reason), "{input}: {}", result.output);
    }
    f.shutdown().await;
}

/// A child that is held for the switch reads nothing, so its message has to arrive before that.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hot_switch_lets_a_child_read_its_message_first() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    f.service.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let (child, gate) = child_in_a_step(&f, &provider, &sid, reads_a_file()).await;
    let next_step = Arc::new(tokio::sync::Notify::new());
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(next_step.clone(), reads_a_file()));
    let switch = async {
        input_is_queued(&f, &child).await;
        parked_manifest(&f.service, 64, &[gate, next_step]).await
    };
    let (sent, _manifest) = tokio::join!(f.subagent(&sid, send_to(&["scan"])), switch);
    assert_eq!(answer(&sent)["items"][0]["state"], "delivered");
    both_show(&f, &sid, &child, "delivered");
    f.service.hot_abort(64, None, "").await.unwrap();
    f.shutdown().await;
}

/// A child closes its actor a moment before it leaves the list of the running children. A switch that looks at it in
/// between waits for it, and one that has ended has nothing to release there.
#[harness_fixture_test::test]
async fn a_hot_switch_waits_for_a_child_that_is_just_ending() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    f.service.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let (child, gate) = child_in_a_step(&f, &provider, &sid, says("Done.")).await;
    let runs = || f.service.registry.subagent_runs.lock().unwrap();
    // Under a name of its own it stays on the list until the test takes it off.
    let rename = |from: &str, to: &str| {
        let run = runs().remove(from).expect("the child is on the list");
        runs().insert(to.to_owned(), run);
    };
    let ended = runs()[&child].done.clone();
    rename(&child, "ends after it was armed");

    let ingress = crate::HotWriteGate::default();
    let looks = || tokio::time::sleep(Duration::from_millis(150));
    let child_ends = async {
        looks().await;
        gate.notify_one();
        f.until("the end of the child", || ended.is_cancelled()).await;
        looks().await;
        rename("ends after it was armed", "ends before it is armed");
        looks().await;
        runs().remove("ends before it is armed").unwrap()
    };
    let (manifest, run) = tokio::join!(f.service.hot_fence_manifest(65, &ingress), child_ends);
    assert!(manifest.is_ok(), "{manifest:?}");

    runs().insert(child.clone(), run);
    let was_live = [(child.clone(), "its last run".to_owned())];
    let blocker = f.service.transient_hot_blocker(&was_live).await.unwrap();
    assert!(blocker.as_ref().is_some_and(|why| why.contains(&child)), "{blocker:?}");
    f.service.hot_abort(65, None, "").await.unwrap();
    f.service.hot_resume_native(65, None, Some("[Deployment 65] Switched to new")).await.unwrap();
    runs().remove(&child);
    f.shutdown().await;
}

/// The question ends the run of the child as its report, and the answer goes on in the same conversation.
#[harness_fixture_test::test]
async fn a_child_that_asks_waits_for_the_answer_of_its_parent() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_med(asks(json!({"text":QUESTION})));
    let child = dispatch(&f, &sid, "scan").await;
    let card = f.until("the question", || notice(&f, &sid, "waiting")).await;
    assert_eq!(card["notification"]["output"], QUESTION, "{card}");
    run_ends(&f, &child).await;
    assert!(f.service.registry.waiting_daemons().is_empty(), "it left nothing running");
    let asked = |request: &PreparedRequest| {
        let text = format!("{:?}", request.messages);
        text.contains(QUESTION) && text.contains("<reply-with>")
    };
    f.until("the turn of the parent", || requests(&provider, &sid).iter().any(asked)).await;
    let listed = &f.service.session_subagents(json!({"session_id":sid})).unwrap()["items"][0];
    let shown = ["status", "state", "resumable"].map(|key| &listed[key]);
    assert_eq!(json!(shown), json!(["waiting", "waiting", true]), "{listed}");
    let ended = &f.events(&child, "run.finished")[0];
    assert_eq!(ended["reason"], format!("asks_parent: {QUESTION}"), "{ended}");
    assert!(f.events(&child, "error.recorded").is_empty(), "a question is no failure");
    assert!(f.events(&sid, "subagent.failed").is_empty());
    assert_eq!(f.events(&sid, "subagent.completed")[0]["status"], "waiting");
    let state: String = f
        .service
        .store
        .read_with(|db| {
            Ok(db.query_row("SELECT state FROM job WHERE session_id=?1 AND kind='subagent'", [&sid], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(state, "succeeded");

    provider.push_med(says("It was b.rs."));
    let sent = f.subagent(&sid, send_to(&["scan"])).await;
    assert!(!sent.is_error && sent.output.contains(&child), "{}", sent.output);
    f.until("the report", || f.events(&sid, "subagent.completed").len() == 2).await;
    let last = requests(&provider, &child).pop().unwrap();
    assert!(has_tool_result(&last, "ask", ASKED, false), "{:?}", last.messages);
    assert!(format!("{:?}", last.messages.last()).contains(MESSAGE), "{:?}", last.messages);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_question_in_the_foreground_is_the_result_of_the_dispatch() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_med(asks(json!({"text":QUESTION, "mode":"pause"})));
    let input = json!({"name":"scan", "task":"scan", "context":"fresh", "background":false});
    let result = f.subagent(&sid, input).await;
    assert!(!result.is_error && result.output.contains(QUESTION), "{}", result.output);
    assert!(result.output.contains("[subagent_question:"), "the parent reads how to answer: {}", result.output);
    f.shutdown().await;
}

/// With mode continue the parent reads the message in a turn of its own, while the child goes on.
#[harness_fixture_test::test]
async fn a_child_can_tell_its_parent_something_and_go_on() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    provider.push_med(asks(json!({"text":QUESTION, "mode":"continue"})));
    provider.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(gate.clone(), says("done")));
    let child = dispatch(&f, &sid, "scan").await;
    let card = f.until("the message", || notice(&f, &sid, "reported")).await;
    let about = ["job_kind", "child_id", "output", "origin_run_id"].map(|key| &card["notification"][key]);
    assert_eq!(json!(about), json!(["subagent_message", child, QUESTION, "test-origin"]), "it belongs to the dispatch");
    f.until("the next step of the child", || requests(&provider, &child).len() == 2).await;
    let told = |request: &PreparedRequest| format!("{:?}", request.messages).contains(QUESTION);
    f.until("the turn of the parent", || requests(&provider, &sid).iter().any(told)).await;
    assert!(f.events(&sid, "subagent.completed").is_empty(), "the child still works");
    let [in_parent, in_child] = [&sid, &child].map(|stream| f.events(stream, "subagent.message"));
    assert_eq!(in_parent, in_child);
    let shown = ["text", "state", "direction", "child_id", "child_name"].map(|key| &in_parent[0][key]);
    assert_eq!(json!(shown), json!([QUESTION, "delivered", "to_parent", child, "scan"]));
    gate.notify_one();
    f.until("the report", || !f.events(&sid, "subagent.completed").is_empty()).await;
    f.shutdown().await;
}

/// A parent that waits for its child reads the message after its own turn, and the message belongs to that turn.
#[harness_fixture_test::test]
async fn a_child_in_the_foreground_can_tell_its_parent_something_too() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let go = json!({"name":"scan", "task":"scan", "context":"fresh", "background":false});
    provider.push_low(tool_call_events("go", "subagent", go));
    provider.push_low(says("PARENT_DONE"));
    provider.push_med(asks(json!({"text":QUESTION, "mode":"continue"})));
    provider.push_med(says("done"));
    send(&f, &sid, "go-turn").await;
    let card = f.until("the message", || notice(&f, &sid, "reported")).await;
    let turn = &f.events(&sid, "run.started")[0]["run_id"];
    assert_eq!(json!([card["notification"]["output"], card["notification"]["origin_run_id"]]), json!([QUESTION, turn]));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_child_whose_parent_is_a_child_too_can_only_pause() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let asks = asks(json!({"text":QUESTION, "mode":"continue"}));
    let (child, gate) = child_in_a_step(&f, &provider, &sid, asks).await;
    let ids = [f.create(), sid.clone()];
    let make_it_a_child = "UPDATE session SET parent_session_id=?1 WHERE id=?2";
    f.service.store.write_with(move |tx, _| Ok(tx.execute(make_it_a_child, ids)?)).unwrap();
    gate.notify_one();
    f.until("the next step of the child", || requests(&provider, &child).len() == 2).await;
    let last = requests(&provider, &child).pop().unwrap();
    assert!(has_tool_result(&last, "ask", "Use mode pause", true), "{:?}", last.messages);
    assert!(f.events(&sid, "subagent.message").is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_main_session_has_no_parent_to_ask() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    provider.push_low(asks(json!({"text":QUESTION})));
    provider.push_low(says("I ask the user."));
    send(&f, &sid, "asks").await;
    assert_eq!(f.finalized(&sid).await["text"], "I ask the user.");
    let last = requests(&provider, &sid).pop().unwrap();
    assert!(has_tool_result(&last, "ask", "ask_parent is for subagents", true), "{:?}", last.messages);
    f.shutdown().await;
}

/// The server warns a running child about its quota the same way. Nobody has to hear that such a notice came too late.
#[test]
fn a_report_names_only_the_unread_messages_of_the_parent() {
    let notice = "Wrap up now.".to_owned();
    assert_eq!(unread_note(std::slice::from_ref(&notice)), "");
    let note = unread_note(&[notice, format!("{FROM_PARENT}\n\n{MESSAGE}")]);
    assert!(note.ends_with(&format!("]\n{MESSAGE}")) && !note.contains("Wrap up"), "{note}");
}
