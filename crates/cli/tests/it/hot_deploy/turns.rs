//! The turn itself: it goes on in the new server, and nothing in it happens twice.

use std::fs;
use std::path::Path;
use std::time::Duration;

use harness_process::path_for_node;
use serde_json::{json, Value};

use super::rig::{Play, Releases, NEW, OLD};
use super::PROMPT;

/// The model asks for the switch itself, and the bridge of the old release brings its turn to the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn the_turn_keeps_its_bridge_and_the_next_one_goes_on_in_the_new_bridge() {
    let releases = Releases::stage();
    let log = releases.old.with_file_name("bridge-turns.jsonl");
    log_turns(&releases.old, OLD, &log);
    log_turns(&releases.new, NEW, &log);
    let turns = || -> Vec<Value> {
        fs::read_to_string(&log).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    };
    let mut rig = releases.start(Play { script: "refresh", policy: "default", ..Default::default() }).await;
    rig.send(PROMPT).await;
    rig.finished().await;

    let before = turns();
    assert_eq!(before.len(), 1, "the switch sent the turn again: {before:?}");
    assert_eq!(before[0]["version"], OLD);
    let bridge = before[0]["pid"].as_u64().unwrap() as u32;
    assert!(harness_tools::is_process_alive(bridge), "the old bridge ended before its session needed another one");
    // For a moment after a turn the bridge still asks for the quota of the account. It is not idle before that.
    tokio::time::sleep(Duration::from_millis(1600)).await;
    rig.send("Ask for the synthetic codeword again").await;
    rig.idle_after("resumed codeword: SAPPHIRE").await;

    let after = turns();
    assert_eq!(after.len(), 2, "{after:?}");
    assert_eq!(after[1]["version"], NEW);
    assert_ne!(after[1]["pid"], before[0]["pid"]);
    assert!(before[0]["conversation"].as_str().is_some_and(|id| !id.is_empty()), "{before:?}");
    assert_eq!(after[1]["conversation"], before[0]["conversation"]);
    assert_eq!(after[1]["cache_read"], 64, "{after:?}");
    assert_eq!(rig.end().history.turns(), 2);
}

/// The bridge of this release writes a line to the log at the end of each turn.
fn log_turns(release: &Path, version: &str, log: &Path) {
    let main = release.join("bridge/claude/main.mjs");
    let mut code = fs::read_to_string(&main).unwrap();
    let hook = "emitEvent: (ev) => {";
    assert!(code.contains(hook), "bridge/claude/main.mjs has no {hook}");
    let line = "{ version, pid: process.pid, conversation: ev.data.session_id, cache_read: ev.data.usage.perRequest[0]?.cache_read }";
    let (log, version) = (json!(path_for_node(log)), json!(version));
    code = code.replace(
        hook,
        &format!(
            "{hook}\n const version = {version};\n if (ev.event === 'turn_completed') appendFileSync({log}, JSON.stringify({line}) + '\\n');"
        ),
    );
    if version == OLD {
        // The bridge of a release before 1.0 does not say whether it can be replaced.
        let answer = "await sendResponse(id, session.getStatus());";
        assert!(code.contains(answer), "bridge/claude/main.mjs has no {answer}");
        code = code.replace(
            answer,
            "const status = session.getStatus(); delete status.hot_replace_ready; await sendResponse(id, status);",
        );
    }
    // The file is a link to the one of the source tree.
    fs::remove_file(&main).unwrap();
    fs::write(main, format!("import {{ appendFileSync }} from 'node:fs';\n{code}")).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs Node and the packages of bridge/claude"]
async fn a_write_that_waits_for_approval_runs_once_after_the_switch() {
    let mut rig = Releases::stage().start(Play { script: "approval", policy: "default", ..Default::default() }).await;
    rig.send(PROMPT).await;
    let asked = rig.chat.events_until("permission.requested").await.pop().unwrap()["data"].take();
    rig.switch().await;
    let written = rig.work.join("approval-witness.txt");
    assert!(!written.exists(), "the write did not wait");
    rig.chat.decide(&asked, "once").await;
    rig.finished().await;
    assert_eq!(fs::read_to_string(written).unwrap(), "approved after GO");

    let history = rig.end().history;
    assert_eq!(history.turns(), 1);
    let one = |kind: &str| match history.all(kind).as_slice() {
        [(place, event)] => (*place, event.data.clone()),
        all => panic!("not one {kind}: {all:?}"),
    };
    let ((asked_at, request), (decided_at, decision)) = (one("permission.requested"), one("permission.resolved"));
    assert_eq!(
        (&request["permission_id"], &decision["permission_id"]),
        (&asked["permission_id"], &asked["permission_id"])
    );
    assert_eq!(decision["decision"], "once");
    let mut changes = history.all("file.change");
    changes.retain(|(_, change)| change.data["phase"] == "applied");
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert!(asked_at < decided_at && decided_at < changes[0].0, "{history:?}");
}
