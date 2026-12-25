//! A window keeps the list of tools it began with when an update of the service brings another one.

use super::*;
use harness_store::meta;

/// One channel for each place that makes a list.
const PLACES: [Channel; 4] = [ClaudeSdk, AgyCli, AgyGateway, Responses];

/// Runs the first turn of a session, and then puts an older list on record, as if another version had made it.
/// Returns the list of this version and the older one.
async fn began_with_an_older_version(channels: &Channels, channel: Channel, sid: &str) -> (Vec<Value>, Vec<Value>) {
    let made = channels.turn(channel, sid).await;
    channels.f.runs_finish(sid, 1).await;
    // It had no tool `effort`, another order, and another text for one of its tools.
    let mut older: Vec<Value> = made.iter().rev().filter(|tool| tool["name"] != "effort").cloned().collect();
    assert_eq!(older.len() + 1, made.len(), "{channel:?}");
    older[0]["description"] = json!("An older text.");
    let (key, list) = (format!("stable_tools:{sid}"), json!(older));
    channels
        .f
        .service
        .store
        .write_with(move |tx, _| {
            let mut record: Value = meta::get(tx, &key)?.expect("the list of the window is on record");
            record["process"] = json!("an older process");
            record["list"] = json!("older");
            meta::set(tx, "tool_catalog:older", &list)?;
            meta::set(tx, &key, &record)
        })
        .unwrap();
    (made, older)
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_window_keeps_its_tools_when_an_update_changes_them_and_the_next_one_gets_the_new() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for channel in PLACES {
        let sid = channels.open(channel, "update", false).await;
        let (made, older) = began_with_an_older_version(&channels, channel, &sid).await;
        assert_eq!(channels.turn(channel, &sid).await, older, "{channel:?}");
        f.runs_finish(&sid, 2).await;

        let window = json!({"session_id": sid, "expected_seq": f.seq(&sid), "mode": "skeletal_handoff"});
        let window = command(&format!("window-{channel:?}"), window);
        f.service.session_context_mutate(&f.admin, "session.compact", window).await.unwrap();
        assert_eq!(channels.turn(channel, &sid).await, made, "{channel:?}");
        f.runs_finish(&sid, 3).await;
    }
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_of_the_user_changes_the_tools_of_a_running_window() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for channel in PLACES {
        let sid = channels.open(channel, "switch", false).await;
        let switch = |on: bool| {
            let patch = json!({"scope": "session", "id": sid, "patch": {"enable_subagents": on}});
            f.service.features_set(&f.admin, command(&format!("{on}-{channel:?}"), patch))
        };
        switch(false).await.unwrap();
        let (without, _) = began_with_an_older_version(&channels, channel, &sid).await;
        switch(true).await.unwrap();
        let tools = channels.turn(channel, &sid).await;
        let (others, added): (Vec<_>, Vec<_>) = tools.into_iter().partition(|tool| without.contains(tool));
        assert_eq!(others, without, "{channel:?}");
        assert!(added.iter().any(|tool| tool["name"] == "subagent"), "{channel:?}");
        f.runs_finish(&sid, 2).await;
    }
    channels.gateway.abort();
}
