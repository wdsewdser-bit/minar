//! A running turn that changes from one server to the next.

use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};

use harness_providers::claude_bridge::{
    ClaudeBridge, ClaudeBridgeConfig, ClaudeBridgeRunner, ClaudeMcpSessionEnv, ClaudeRunningBatch, SpawnedClaudeBridge,
};
use harness_types::{BackendEvent, ModelEvent, ProviderError, ThinkingLevel};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::scripted_bridge::{
    accept, answer_init, bridge_config, drain, finish_turn, next_item, HotRunner, ScriptedBridge,
};

fn assistant_text(uuid: &str) -> Value {
    json!({"type":"event","event":"stream_message","data":{
        "type":"assistant","session_id":"cs-regression","uuid":uuid,"message":{"content":[{"type":"text","text":uuid}]}
    }})
}

/// Parks the turn for one deploy and cuts its output for another one, normally the same.
fn park(emit: &dyn Fn(Value), parked: u64, cut: u64) {
    emit(json!({"type":"event","event":"hot_parked","data":{"deploy_id":parked}}));
    emit(json!({"type":"event","event":"hot_fence","data":{"deploy_id":cut}}));
}

fn handed_over(event: &Result<BackendEvent, ProviderError>) -> Option<&Value> {
    match event {
        Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "keeper_fence" => {
            Some(&item.payload)
        }
        _ => None,
    }
}

#[tokio::test]
async fn a_parked_turn_goes_on_in_the_next_server_which_replaces_the_process_once_it_is_idle() {
    let old_bridge = json!({"session_id":"cs-regression","state":"Idle","pending":{"requests":[],"open_tools":[]}});
    let mut drained_long_ago = old_bridge.clone();
    drained_long_ago["last_turn_summary"] = json!({"at_ms":1});
    let cases = [
        (json!({"session_id":"cs-regression","hot_replace_ready":true}), false, true),
        (json!({"session_id":"cs-regression","hot_replace_ready":false}), false, false),
        (json!({"session_id":"another","hot_replace_ready":true}), false, false),
        (drained_long_ago.clone(), false, true),
        (drained_long_ago, true, false),
        (old_bridge, false, false),
    ];
    for (status, background_task, replaced) in cases {
        let answer = status.clone();
        let runner =
            Arc::new(HotRunner(ScriptedBridge::new(Arc::new(move |req, emit| match req["op"].as_str().unwrap() {
                "initialize" => answer_init(req, emit),
                "status" => emit(json!({"type":"response","id":req["id"],"ok":true,"result":answer})),
                "send_turn" => {
                    accept(req, emit);
                    if req["params"]["prompt"] == "first" {
                        emit(assistant_text("middle"));
                        park(emit, 7, 7);
                    } else {
                        finish_turn(emit, "next");
                    }
                }
                _ => accept(req, emit),
            }))));
        let turn = |bridge: &ClaudeBridge, run: &str| {
            let cancel = CancellationToken::new();
            bridge.run_turn("hot", run, "haiku", ".", vec![], run, None, ThinkingLevel::Low, cancel)
        };
        let old = ClaudeBridge::with_runner(bridge_config(), runner.clone());
        let mut stream = turn(&old, "first").await.unwrap();
        let fence = loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(30), next_item(&mut stream)).await;
            if let Some(fence) = handed_over(&event.unwrap().expect("the turn goes on")) {
                break fence.clone();
            }
        };
        assert_eq!(fence["deploy_id"], 7);
        let batch: ClaudeRunningBatch = serde_json::from_value(fence["provider"].clone()).unwrap();
        old.hot_preserve("hot", "first").unwrap();
        let before = runner.0.recorded_rpcs.lock().unwrap().len();

        let new = ClaudeBridge::with_runner(bridge_config(), runner.clone());
        let prepared = new.prepare_running_batch("hot").unwrap();
        let rest = new.attach_running_batch(batch, prepared, ClaudeMcpSessionEnv::default(), CancellationToken::new());
        let rest = rest.await.unwrap();
        assert_eq!(new.active_turn_run_id("hot").as_deref(), Some("first"));
        let stdout = runner.0.stdout_control.lock().unwrap().clone().unwrap();
        let emit = |frame: Value| stdout.send(format!("{frame}\n").into_bytes()).unwrap();
        emit(assistant_text("middle"));
        if background_task {
            emit(json!({"type":"event","event":"stream_message","data":{"type":"system","session_id":"cs-regression",
                "subtype":"background_tasks_changed","tasks":[{"task_id":"still-running"}]}}));
        }
        finish_turn(&emit, "last");
        let events = drain(rest).await;
        assert!(matches!(events.last(), Some(Ok(BackendEvent::Model(ModelEvent::Finished { .. })))), "{events:?}");
        assert_eq!(new.session_observed_anchors("hot"), ["middle", "last"]);
        assert!(!new.has_active_turn("hot"));

        let events = drain(turn(&new, "second").await.unwrap()).await;
        assert!(events.iter().all(Result::is_ok), "{status}: {events:?}");
        assert_eq!(new.session_observed_anchors("hot"), ["middle", "last", "next"], "{status}");
        let sent = runner.0.recorded_rpcs.lock().unwrap().clone();
        let reused = sent[..before].iter().any(|rpc| rpc["id"] == sent[before]["id"]);
        assert!(!reused, "a late answer to the old server must not match");
        let ops: Vec<_> = sent[before..].iter().map(|rpc| rpc["op"].as_str().unwrap()).collect();
        let expected: &[&str] =
            if replaced { &["status", "initialize", "send_turn"] } else { &["status", "send_turn"] };
        assert_eq!(ops, expected, "{status}");
    }
}

/// Everything that the release before wrote is still read, and written under the same name.
#[test]
fn a_turn_that_the_release_before_handed_over_is_understood() {
    fn compare(old: &Value, new: &Value, path: &str, lost: &mut Vec<String>) {
        let Some(fields) = old.as_object() else {
            return if old != new {
                lost.push(format!("{path}: {old} became {new}"))
            };
        };
        for (name, value) in fields {
            match new.get(name) {
                Some(now) => compare(value, now, &format!("{path}.{name}"), lost),
                None => lost.push(format!("{path}.{name} is gone")),
            }
        }
    }
    let old: Value = serde_json::from_str(include_str!("../../fixtures/handed_over_claude_turn.json")).unwrap();
    let batch: ClaudeRunningBatch = serde_json::from_value(old.clone()).unwrap();
    let mut lost = Vec::new();
    compare(&old, &serde_json::to_value(&batch).unwrap(), "turn", &mut lost);
    assert!(lost.is_empty(), "{lost:#?}");
}

#[tokio::test]
async fn a_turn_changes_hands_only_in_the_middle_and_for_the_deploy_that_parked_it() {
    let result = |is_error: bool| json!({"type":"event","event":"turn_completed","data":{"session_id":"cs-regression","is_error":is_error}});
    let fault = json!({"type":"event","event":"state_changed","data":{"to":"Failed"}});
    let cases = [
        ("in the middle", vec![assistant_text("a")], 7, true),
        ("parked for another deploy", vec![assistant_text("a")], 6, false),
        ("before the native session is known", vec![], 7, false),
        ("after the result", vec![assistant_text("a"), result(false)], 7, false),
        ("after an error result", vec![assistant_text("a"), result(true)], 7, false),
        ("after a fault", vec![assistant_text("a"), fault], 7, false),
    ];
    for (case, frames, parked, changes_hands) in cases {
        let runner = ScriptedBridge::new(Arc::new(move |req, emit| match req["op"].as_str().unwrap() {
            "initialize" => answer_init(req, emit),
            "send_turn" => {
                accept(req, emit);
                frames.iter().cloned().for_each(emit);
                park(emit, parked, 7);
                finish_turn(emit, "end");
            }
            _ => accept(req, emit),
        }));
        // After a fault nothing says why, so that turn waits for this limit.
        let limit = std::time::Duration::from_secs(1);
        let config = ClaudeBridgeConfig { rpc_timeout: limit, ..bridge_config() };
        let bridge = ClaudeBridge::with_runner(config, Arc::new(HotRunner(runner)));
        let cancel = CancellationToken::new();
        let turn = bridge.run_turn("cut", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel);
        let events = drain(turn.await.unwrap()).await;
        assert_eq!(events.iter().any(|event| handed_over(event).is_some()), changes_hands, "{case}: {events:?}");
    }

    let runner = ScriptedBridge::new(Arc::new(|req, emit| match req["op"].as_str().unwrap() {
        "initialize" => answer_init(req, emit),
        "interrupt" => {
            park(emit, 7, 7);
            finish_turn(emit, "end");
        }
        _ => {
            accept(req, emit);
            emit(assistant_text("a"));
        }
    }));
    let bridge = ClaudeBridge::with_runner(bridge_config(), Arc::new(HotRunner(runner)));
    let cancel = CancellationToken::new();
    let turn = bridge.run_turn("cut", "run", "haiku", ".", vec![], "go", None, ThinkingLevel::Low, cancel.clone());
    let turn = turn.await.unwrap();
    cancel.cancel();
    let events = drain(turn).await;
    assert!(matches!(events.last(), Some(Err(ProviderError::Cancelled))), "{events:?}");
    assert!(!events.iter().any(|event| handed_over(event).is_some()), "being cancelled: {events:?}");
}

#[test]
fn hot_ready_reserves_the_existing_transport_without_spawning_reading_or_killing() {
    struct Unread;
    impl Read for Unread {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            panic!("pre-GO consumed the suffix")
        }
    }
    struct Runner;
    impl ClaudeBridgeRunner for Runner {
        fn supports_hot_attach(&self) -> bool {
            true
        }
        fn spawn(
            &self,
            _: &Path,
            _: &Path,
            _: &Path,
            _: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            panic!("a missing retained transport must not cause a new Claude turn")
        }
        fn attach_session(&self, s: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
            if s != "retained" {
                return Err(ProviderError::Protocol { message: "no retained bridge".into() });
            }
            Ok(SpawnedClaudeBridge {
                stdin: Box::new(std::io::sink()),
                stdout: Box::new(Unread),
                kill: Arc::new(|| panic!("aborted candidate killed the SDK")),
            })
        }
    }
    let bridge = ClaudeBridge::with_runner(ClaudeBridgeConfig::default(), Arc::new(Runner));
    assert!(bridge.prepare_running_batch("missing").is_err());
    drop(bridge.prepare_running_batch("retained").unwrap());
}

#[tokio::test]
async fn reset_waits_for_background_close_before_respawning_same_keeper_bridge() {
    // Mirrors the keeper: session:<id> stays registered until its kill (bridge_stop) runs.
    struct KeeperLike {
        inner: ScriptedBridge,
        live: Arc<Mutex<std::collections::HashSet<String>>>,
    }
    impl ClaudeBridgeRunner for KeeperLike {
        fn spawn_session(
            &self,
            sid: &str,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            let id = format!("session:{sid}");
            if !self.live.lock().unwrap().insert(id.clone()) {
                return Err(ProviderError::Transport {
                    message: "Claude keeper: bridge already exists".into(),
                    retryable: false,
                });
            }
            let mut spawned = self.inner.spawn(node, script, cwd, env)?;
            let (inner_kill, live) = (spawned.kill.clone(), self.live.clone());
            spawned.kill = Arc::new(move || {
                inner_kill();
                live.lock().unwrap().remove(&id);
            });
            Ok(spawned)
        }
        fn spawn(
            &self,
            node: &Path,
            script: &Path,
            cwd: &Path,
            env: &[(String, String)],
        ) -> Result<SpawnedClaudeBridge, ProviderError> {
            self.inner.spawn(node, script, cwd, env)
        }
    }
    let runner = Arc::new(KeeperLike {
        inner: ScriptedBridge::new(Arc::new(|req, emit| match req["op"].as_str().unwrap_or("") {
            "initialize" => answer_init(req, emit),
            "send_turn" => {
                accept(req, emit);
                finish_turn(emit, "anchor");
            }
            // The old bridge is slow to answer shutdown, so the close runs in the background for a while.
            "shutdown" => std::thread::sleep(std::time::Duration::from_millis(300)),
            _ => accept(req, emit),
        })),
        live: Arc::default(),
    });
    let mut cfg = bridge_config();
    cfg.shutdown_timeout = std::time::Duration::from_secs(2);
    let bridge = ClaudeBridge::with_runner(cfg, runner);
    for prompt in ["first", "after-reset"] {
        let stream = bridge
            .run_turn("reset", prompt, "haiku", ".", vec![], prompt, None, ThinkingLevel::Low, CancellationToken::new())
            .await
            .unwrap_or_else(|e| panic!("{prompt}: {e}"));
        assert!(drain(stream).await.iter().any(|i| matches!(i, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
        // Context handoff / model switch: drop the native conversation, then start right away.
        bridge.close_session("reset");
    }
}
