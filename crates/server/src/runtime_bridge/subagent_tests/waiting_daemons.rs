//! The services of a child that waits for an answer. They run on until its next run, through a hot switch too, and end
//! as soon as nobody will answer any more.

use super::messages::{
    active_checkpoint, answer, asks, dispatch, requests, revert_to, run_ends, says, send_to, QUESTION,
};
use super::*;
use crate::runtime_bridge::hot::busy_children_tests::keeper::KeptCommands;
use crate::runtime_bridge::test_support::SERVE;
use harness_tools::is_process_alive;

/// The process of the service that the child left running when it asked.
fn left_running(service: &RuntimeService, child: &str) -> Option<u32> {
    service.registry.waiting_daemons().get(child)?.status("dev").unwrap().pid
}

/// The child "scan" starts a service and asks. Its parent has read the question in a turn of its own.
async fn waiting_child(f: &Fixture, provider: &RecordingSubagentProvider, sid: &str) -> (String, u32) {
    let turns = f.events(sid, "run.finished").len();
    provider.push_med(tool_call_events("serve", "daemon_start", json!({"id":"dev", "cmd":SERVE})));
    provider.push_med(asks(json!({"text":QUESTION})));
    let child = dispatch(f, sid, "scan").await;
    run_ends(f, &child).await;
    f.runs_finish(sid, turns + 1).await;
    f.at_rest(sid).await;
    let pid = left_running(&f.service, &child).expect("the service of the child");
    assert!(is_process_alive(pid));
    (child, pid)
}

#[harness_fixture_test::test]
async fn the_next_run_of_a_child_goes_on_with_the_services_of_the_last_one() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let (child, pid) = waiting_child(&f, &provider, &sid).await;
    let blocker = f.service.persistent_hot_blocker();
    assert!(blocker.is_some_and(|reason| reason.contains(&child)), "without a keeper it would end with this process");
    provider.push_med(tool_call_events("look", "daemon_logs", json!({"id":"dev"})));
    provider.push_med(says("It was b.rs."));
    let sent = f.subagent(&sid, send_to(&["scan"])).await;
    assert!(!sent.is_error, "{}", sent.output);
    f.until("the report", || f.events(&sid, "subagent.completed").len() == 2).await;
    let last = requests(&provider, &child).pop().unwrap();
    assert!(has_tool_result(&last, "look", &format!("\"pid\":{pid}"), false), "{:?}", last.messages);
    assert!(f.service.registry.waiting_daemons().is_empty(), "it does not wait any more");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn stop_ends_the_services_of_a_waiting_child() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let (child, pid) = waiting_child(&f, &provider, &sid).await;
    // A warm cache holds the tools of the last run in the same way.
    let _held = f.service.registry.waiting_daemons();
    let stop = json!({"action":"stop", "names":["scan"]});
    let stopped = answer(&f.subagent(&sid, stop.clone()).await);
    let item = ["name", "child_id", "state"].map(|key| &stopped["items"][0][key]);
    assert_eq!(json!([item, stopped["not_running"]]), json!([["scan", child, "stopped"], []]), "{stopped}");
    assert!(!is_process_alive(pid));
    assert_eq!(answer(&f.subagent(&sid, stop).await)["not_running"], json!(["scan"]));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn a_revert_ends_the_services_of_a_child_only_if_it_takes_back_the_dispatch() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    send(&f, &sid, "first-turn").await;
    f.runs_finish(&sid, 1).await;
    let before = active_checkpoint(&f, &sid).await;
    let (child, pid) = waiting_child(&f, &provider, &sid).await;
    let after = active_checkpoint(&f, &sid).await;
    send(&f, &sid, "last-turn").await;
    f.runs_finish(&sid, 3).await;
    revert_to(&f, &sid, &after).await;
    assert_eq!(left_running(&f.service, &child), Some(pid));
    revert_to(&f, &sid, &before).await;
    assert!(!is_process_alive(pid));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn the_services_of_a_waiting_child_end_when_its_parent_is_archived() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let (_, pid) = waiting_child(&f, &provider, &sid).await;
    let archive = json!({"session_id":sid, "expected_seq":f.seq(&sid), "archived":true});
    f.service.session_archive(&f.admin, command("archive", archive)).await.unwrap();
    assert!(!is_process_alive(pid));
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hot_switch_takes_the_services_of_a_waiting_child_along() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let (old, keeper) = (&f.service, Arc::new(KeptCommands::default()));
    old.registry.set_keeper_processes(keeper.clone()).unwrap();
    let (child, pid) = waiting_child(&f, &provider, &sid).await;
    assert_eq!(old.persistent_hot_blocker(), None);

    let given_up = old.detach_keeper_tools().unwrap().unwrap();
    old.restore_keeper_tools_after_go(given_up, false).await.unwrap();
    assert_eq!(left_running(old, &child), Some(pid));

    let handoff = old.detach_keeper_tools().unwrap().unwrap();
    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.set_keeper_processes(keeper).unwrap();
    let bindings = old.default_bindings.lock().unwrap().clone();
    let next = RuntimeService::assemble_pre_resume(old.store.clone(), dispatcher, registry, bindings);
    next.restore_keeper_tools_after_go(handoff, true).await.unwrap();
    old.shutdown().await;
    assert_eq!(left_running(&next, &child), Some(pid));
    let log = || next.registry.waiting_daemons()[&child].logs("dev", Default::default()).unwrap().text;
    f.until("its first line, which the new process reads too", || log().contains("ready")).await;
    next.shutdown().await;
    assert!(!is_process_alive(pid));
}
