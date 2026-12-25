//! A window keeps the tools it began with, and the prompt that names them, when an update of the service brings others.

use super::*;
use harness_runtime::{ContextAssemblyConfig, TowerEngine};
use harness_store::meta;

/// The modes, and what the prompt calls them.
const MODES: [(ToolSurfaceMode, &str); 2] =
    [(ToolSurfaceMode::Compact2, "compact_2"), (ToolSurfaceMode::ClassicTools, "classic_tools")];
const MODEL: &str = "responses/claude-opus-5-5";

/// Every channel, in the mode of the tools that new sessions take.
async fn every_channel(channels: &Channels, mode: ToolSurfaceMode) -> impl Iterator<Item = Channel> {
    let machine = json!({"scope": "machine", "patch": {"tool_surface_mode": mode}});
    let f = &channels.f;
    f.service.features_set(&f.admin, command(&format!("{mode:?}"), machine)).await.unwrap();
    std::iter::once(ClaudeSdk).chain(OTHERS.iter().copied())
}

/// Puts an older list of tools on record for the window of a session that has offered `made`, as if another version of
/// the service had begun it. Returns that list.
fn began_with_an_older_version(f: &Fixture, sid: &str, made: &[Value]) -> Vec<Value> {
    // It had no tool `report`, another order, and another text for one of its tools.
    let mut older: Vec<Value> = made.iter().rev().filter(|tool| tool["name"] != "report").cloned().collect();
    assert_eq!(older.len() + 1, made.len(), "{sid}");
    older[0]["description"] = json!("An older text.");
    let (key, digest, list) = (format!("stable_tools:{sid}"), format!("older-{sid}"), json!(older));
    let write = move |tx: &rusqlite::Transaction<'_>, _: &Path| {
        let mut record: Value = meta::get(tx, &key)?.expect("the list of the window is on record");
        record["process"] = json!("an older process");
        record["list"] = json!(digest);
        // It had one switch less.
        let mut switches: Value = serde_json::from_str(record["switches"]["features"].as_str().unwrap()).unwrap();
        switches.as_object_mut().unwrap().remove("enable_chat_image_preview");
        record["switches"]["features"] = json!(switches.to_string());
        meta::set(tx, &format!("tool_catalog:{digest}"), &list)?;
        meta::set(tx, &key, &record)
    };
    f.service.store.write_with(write).unwrap();
    older
}

/// The line of a prompt that names the tools.
fn tool_line(layers: &[String]) -> String {
    let lines: Vec<_> = layers[0].lines().filter(|line| line.starts_with("工具面模式: ")).collect();
    assert_eq!(lines.len(), 1, "{}", layers[0]);
    lines[0].to_owned()
}

/// The line that names these tools.
fn line_of<'a>(mode: &str, tools: impl IntoIterator<Item = &'a Value>) -> String {
    let names: Vec<_> = tools.into_iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    format!("工具面模式: {mode} [{}]", names.join(", "))
}

/// How the last request of a session named its tools.
fn named_by(f: &Fixture, sid: &str) -> String {
    let parents = f.service.registry.cache_keepalive.parents.lock().unwrap();
    tool_line(&parents.get(sid).expect("the last request of the session").system_layers)
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_window_keeps_its_tools_when_an_update_changes_them_and_the_next_one_gets_the_new() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for (mode, name) in MODES {
        for channel in every_channel(&channels, mode).await {
            let sid = channels.open(channel, &format!("update-{mode:?}"), false).await;
            let made = channels.turn(channel, &sid).await;
            f.runs_finish(&sid, 1).await;
            let line = named_by(f, &sid);
            assert_eq!(line, line_of(name, &made), "{channel:?}");
            let older = began_with_an_older_version(f, &sid, &made);
            assert_eq!(channels.turn(channel, &sid).await, older, "{mode:?} {channel:?}");
            f.runs_finish(&sid, 2).await;
            assert_eq!(named_by(f, &sid), line, "{mode:?} {channel:?}");

            let window = json!({"session_id": sid, "expected_seq": f.seq(&sid), "mode": "skeletal_handoff"});
            let window = command(&format!("window-{sid}"), window);
            f.service.session_context_mutate(&f.admin, "session.compact", window).await.unwrap();
            assert_eq!(channels.turn(channel, &sid).await, made, "{mode:?} {channel:?}");
            f.runs_finish(&sid, 3).await;
            assert_eq!(named_by(f, &sid), line, "{mode:?} {channel:?}");
        }
    }
    channels.gateway.abort();
}

/// What the actor stores when the bridge of the Claude SDK has opened a window inside a turn.
fn the_bridge_opens_a_window(f: &Fixture, sid: &str) {
    let switch = json!({
        "backend_kind": "claude-bridge", "run_id": "r", "old_ref": "old", "new_ref": format!("new-{}", f.seq(sid)),
        "token": "token", "input_tokens": 1, "forced": false, "system_prompt": null,
    });
    harness_runtime::rewind::execute_store_bridge_handoff(
        &f.service.store,
        &SessionId::new(sid),
        &mut TowerEngine::new(ContextAssemblyConfig::default()),
        &HarnessFeatures::default(),
        &[],
        0,
        serde_json::from_value(switch).unwrap(),
    )
    .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_that_the_bridge_opened_inside_a_turn_keeps_its_tools_until_its_cache_is_gone() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let sid = channels.open(ClaudeSdk, "by-bridge", false).await;
    let made = channels.turn(ClaudeSdk, &sid).await;
    f.runs_finish(&sid, 1).await;
    let older = began_with_an_older_version(f, &sid, &made);
    for runs in [2, 4] {
        the_bridge_opens_a_window(f, &sid);
        for runs in [runs, runs + 1] {
            assert_eq!(channels.turn(ClaudeSdk, &sid).await, older, "turn {runs}");
            f.runs_finish(&sid, runs).await;
        }
    }
    // Every window of such a session begins inside a turn. So the update has to come at another time.
    let stream = sid.clone();
    let hour = "UPDATE event SET at_ms=at_ms-3600000 WHERE stream_id=?1";
    f.service.store.write_with(move |tx, _| Ok(tx.execute(hour, [stream])?)).unwrap();
    assert_eq!(channels.turn(ClaudeSdk, &sid).await, made);
    f.runs_finish(&sid, 6).await;
    channels.gateway.abort();
}

/// The versions before 1.0 kept the list of a window, and did not write down how its prompt names the tools.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_from_before_1_0_goes_on_with_the_tools_that_its_prompt_named() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for channel in [ClaudeSdk, ClaudeInteractive, Responses] {
        let sid = channels.open(channel, "unnamed", false).await;
        let made = channels.turn(channel, &sid).await;
        f.runs_finish(&sid, 1).await;
        let older = began_with_an_older_version(f, &sid, &made);
        let key = format!("stable_tools:{sid}");
        let forget = move |tx: &rusqlite::Transaction<'_>, _: &Path| {
            let mut record: Value = meta::get(tx, &key)?.unwrap();
            record.as_object_mut().unwrap().remove("line").expect("the line of the window is on record");
            meta::set(tx, &key, &record)
        };
        f.service.store.write_with(forget).unwrap();
        // On the Claude SDK the prompt did not name the tools of the window.
        let own =
            |tool: &&Value| channel != ClaudeSdk || !crate::bridge_mcp::window::tool(tool["name"].as_str().unwrap());
        let line = line_of("compact_2", older.iter().filter(own));
        for runs in [2, 3] {
            assert_eq!(channels.turn(channel, &sid).await, older, "{channel:?}");
            f.runs_finish(&sid, runs).await;
            assert_eq!(named_by(f, &sid), line, "{channel:?}");
        }
    }
    channels.gateway.abort();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_of_the_user_changes_the_tools_of_a_running_window() {
    let channels = Channels::new().await;
    let f = &channels.f;
    for channel in every_channel(&channels, ToolSurfaceMode::Compact2).await {
        let sid = channels.open(channel, "switch", false).await;
        let switch = |on: bool| {
            let patch = json!({"scope": "session", "id": sid, "patch": {"enable_subagents": on}});
            f.service.features_set(&f.admin, command(&format!("{on}-{channel:?}"), patch))
        };
        switch(false).await.unwrap();
        let without = channels.turn(channel, &sid).await;
        f.runs_finish(&sid, 1).await;
        began_with_an_older_version(f, &sid, &without);
        switch(true).await.unwrap();
        let tools = channels.turn(channel, &sid).await;
        let (others, added): (Vec<_>, Vec<_>) = tools.into_iter().partition(|tool| without.contains(tool));
        assert_eq!(others, without, "{channel:?}");
        assert!(added.iter().any(|tool| tool["name"] == "subagent"), "{channel:?}");
        f.runs_finish(&sid, 2).await;
    }
    channels.gateway.abort();
}

/// Lets a child over an API answer once. Returns its session, its tools and how its prompt names them.
async fn child_answers(f: &Fixture, parent: &str, input: Value) -> (String, Vec<Value>, String) {
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "ok".into() }]);
    let result = f.subagent(parent, input).await;
    let child = result.output.split("\"child_id\":\"").nth(1).expect(&result.output).split('"').next().unwrap();
    let requests = f.model.requests.lock().unwrap();
    let request =
        requests.iter().rev().find(|request| request.session_id.0 == child).expect("the request of the child");
    let tools = request.tools_schema["tools"].as_array().unwrap().clone();
    (child.to_owned(), tools, tool_line(&request.system_layers))
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_that_goes_on_after_an_update_keeps_its_tools_and_its_prompt() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let parent = channels.open(Responses, "parent", false).await;
    let fresh = || json!({"background": false, "context": "fresh", "task": "look", "tier": "high", "model": MODEL});
    let go_on = |child: &str| json!({"background": false, "resume": child, "task": "go on"});

    let (child, made, line) = child_answers(f, &parent, fresh()).await;
    assert_eq!(line, line_of("classic_tools", &made));
    let older = began_with_an_older_version(f, &child, &made);
    assert_eq!(child_answers(f, &parent, go_on(&child)).await, (child, older, line));

    // The versions before kept no record of the tools of a child, only its prompts.
    let (child, made, _) = child_answers(f, &parent, fresh()).await;
    let line = "工具面模式: classic_tools [read, history]";
    let prompt = f.service.store.put_blob(format!("[Layer 1]\n\n{line}\n").as_bytes(), "text/plain").unwrap();
    let key = format!("stable_tools:{child}");
    f.service.store.write_with(move |tx, _| meta::delete(tx, &key)).unwrap();
    let prompt = json!({"prompt_hash": prompt.blake3, "output_ref": prompt, "step_id": "older"});
    persistence::commit_stream_event(&f.service.dispatcher, &child, "system.prompt", "older", prompt).await.unwrap();
    for _ in 0..2 {
        let expected = (child.clone(), made.clone(), line.to_owned());
        assert_eq!(child_answers(f, &parent, go_on(&child)).await, expected);
    }
    channels.gateway.abort();
}

/// Otherwise it would not share the cache of its parent.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fork_over_an_api_begins_with_the_tools_and_the_prompt_that_its_parent_sent_last() {
    let channels = Channels::new().await;
    let f = &channels.f;
    let parent = channels.open(Responses, "parent", false).await;
    let made = channels.turn(Responses, &parent).await;
    f.runs_finish(&parent, 1).await;
    let older = began_with_an_older_version(f, &parent, &made);
    assert_eq!(channels.turn(Responses, &parent).await, older);
    f.runs_finish(&parent, 2).await;
    let fork = json!({"background": false, "context": "fork", "task": "look", "model": MODEL});
    let (_, tools, line) = child_answers(f, &parent, fork).await;
    assert_eq!((tools, line), (older, named_by(f, &parent)));
    channels.gateway.abort();
}
