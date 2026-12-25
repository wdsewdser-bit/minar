//! What the bridge says about itself when it starts.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use harness_providers::claude_bridge::{ClaudeBridge, ClaudeBridgeConfig};
use harness_types::{BackendEvent, ProviderError, SquashStrategy, ThinkingLevel};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::scripted_bridge::{answer_init, bridge_config, next_item, rewind_to, ScriptedBridge};

#[test]
fn a_failed_self_check_without_warnings_still_says_what_is_missing() {
    let report = harness_providers::claude_bridge::self_check_from_init(
        &json!({"selfcheck":{"sdk":{"available":true,"resume_session_at_supported":false},"cli":{"available":false},"preferred_transport":"sdk","rewind_available":false,"can_tail_strip_thinking":false,"warnings":[]}}),
        true,
    );
    assert!(report.available);
    assert!(!report.rewind_available);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.code == "REWIND_UNAVAILABLE_DEGRADED" && w.message.contains("chat still works")));
    assert!(report.warnings.iter().any(|w| w.code == "TAIL_STRIP_UNAVAILABLE_DEGRADED"));
}

#[tokio::test]
async fn each_channel_starts_the_bridge_with_its_own_environment() {
    use harness_providers::ClaudeChannel;
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        emit(json!({"type":"response","id":req["id"],"ok":true,"result": {
            "preferred_transport":"sdk","selfcheck":{"sdk":{"available":true,"resume_session_at_supported":true}}
        }}));
    })));
    let bridge = ClaudeBridge::with_runner(
        ClaudeBridgeConfig {
            bridge_script: Some(PathBuf::from("fake_main.mjs")),
            extra_env: vec![("CLAUDE_CODE_ENTRYPOINT".into(), "existing".into())],
            ..Default::default()
        },
        runner.clone(),
    );
    assert_eq!(bridge.channel(), ClaudeChannel::Sdk);
    assert!(bridge.startup_self_check().await.available);
    bridge.set_channel(ClaudeChannel::SdkHarness);
    assert!(bridge.cached_self_check().is_none());
    assert!(bridge.startup_self_check().await.available);
    bridge.set_channel(ClaudeChannel::Sdk);
    assert!(bridge.startup_self_check().await.available);
    let envs = runner.spawn_env.lock().unwrap();
    let value = |i: usize, key: &str| envs[i].iter().find(|(k, _)| k == key).unwrap().1.as_str();
    assert_eq!((value(0, "HARNESS_CLAUDE_CHANNEL"), value(0, "CLAUDE_CODE_ENTRYPOINT")), ("sdk", "existing"));
    assert_eq!((value(1, "HARNESS_CLAUDE_CHANNEL"), value(1, "CLAUDE_CODE_ENTRYPOINT")), ("sdk_harness", "harness"));
    assert_eq!(value(2, "CLAUDE_CODE_ENTRYPOINT"), "existing");
}

#[tokio::test]
async fn a_self_check_that_ends_after_a_channel_switch_says_nothing_about_the_new_channel() {
    use harness_providers::ClaudeChannel;
    let (release, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let runner = ScriptedBridge::new(Arc::new(move |req, emit| {
        if req["op"] == "initialize" {
            wait.lock().unwrap().recv().unwrap();
        }
        answer_init(req, emit);
    }));
    let config = ClaudeBridgeConfig { init_timeout: std::time::Duration::from_secs(30), ..bridge_config() };
    let bridge = ClaudeBridge::with_runner(config, Arc::new(runner));
    let check = bridge.startup_self_check();
    bridge.set_channel(ClaudeChannel::InteractiveCli);
    release.send(()).unwrap();
    assert!(check.await.rewind_available);
    assert!(bridge.cached_self_check().is_none());
    assert!(!bridge.capabilities().rewind_available);

    bridge.set_channel(ClaudeChannel::default());
    release.send(()).unwrap();
    bridge.startup_self_check().await;
    assert!(bridge.cached_self_check().is_some_and(|report| report.rewind_available));
    assert!(bridge.capabilities().rewind_available);
}

#[tokio::test]
async fn selfcheck_degradation_is_explicit_and_rejects_rewind_with_reason() {
    // Case A: Spawn / node binary failure -> explicit degraded report, never silent.
    let runner_fail = Arc::new(ScriptedBridge::failing("node executable missing"));
    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge_fail = ClaudeBridge::with_runner(cfg.clone(), runner_fail);
    let rep_fail = bridge_fail.startup_self_check().await;
    assert!(!rep_fail.available);
    assert!(!rep_fail.rewind_available);
    assert!(!rep_fail.can_tail_strip_thinking);
    assert!(rep_fail.error.as_deref().unwrap_or("").contains("node executable missing"));
    assert!(rep_fail.warnings.iter().any(|w| w.code == "CLAUDE_BRIDGE_STARTUP_DEGRADED"));

    // Case B: CLI available without --resume-session-at -> rewind_available=false, emits warning, RewindTo returns
    // CapabilityUnsupported.
    let runner_no_rewind = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        let id = req["id"].clone();
        match req["op"].as_str().unwrap_or("") {
            "initialize" => {
                emit(json!({
                    "type": "response",
                    "id": id,
                    "ok": true,
                    "result": {
                        "state": "Idle",
                        "preferred_transport": "cli",
                        "capabilities": {
                            "rewind_available": false,
                            "can_tail_strip_thinking": true
                        },
                        "selfcheck": {
                            "sdk": { "available": false, "resume_session_at_supported": false, "error": "SDK missing" },
                            "cli": { "available": true, "version": "2.1.0", "resume_session_at_supported": false, "error": "unknown option --resume-session-at" },
                            "rewind_available": false,
                            "preferred_transport": "cli",
                            "can_tail_strip_thinking": true,
                            "warnings": [{
                                "code": "REWIND_UNAVAILABLE_DEGRADED",
                                "message": "Degraded to window-handoff compaction only"
                            }]
                        }
                    }
                }));
            }
            "send_turn" => {
                emit(
                    json!({ "type": "response", "id": id, "ok": true, "result": { "accepted": true, "turn_id": "t1" } }),
                );
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Idle", "to": "Requesting" } }),
                );
                emit(json!({ "type": "event", "event": "stream_message", "data": {
                    "type": "assistant", "session_id": "cs-deg", "uuid": "u-deg-1",
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "hello" }] }
                }}));
                emit(json!({ "type": "event", "event": "turn_completed", "data": {
                    "session_id": "cs-deg", "safe_rewind_anchor": "u-deg-1", "is_error": false,
                    "usage": { "resultUsage": { "input": 5, "cache_read": 0, "cache_write": 100, "output": 2 } }
                }}));
                emit(
                    json!({ "type": "event", "event": "state_changed", "data": { "from": "Draining", "to": "Idle" } }),
                );
            }
            "shutdown" => {
                emit(json!({ "type": "response", "id": id, "ok": true, "result": { "state": "Closed" } }));
            }
            _ => {}
        }
    })));

    let bridge_deg = ClaudeBridge::with_runner(cfg, runner_no_rewind);
    let report = bridge_deg.startup_self_check().await;
    assert!(report.available, "a bridge without rewind still answers");
    assert_eq!(report.capabilities.squash_strategy, SquashStrategy::ResumeSessionAt);
    assert!(!report.capabilities.rewind_available);
    assert!(!bridge_deg.capabilities().rewind_available);

    let mut stream = bridge_deg
        .run_turn(
            "s-deg",
            "r-1",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "hi",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await
        .expect("turn succeeds in degraded mode");
    let mut warnings = Vec::new();
    while let Some(item) = next_item(&mut stream).await {
        if let Ok(BackendEvent::Warning { message }) = item {
            warnings.push(message);
        }
    }
    assert!(warnings.iter().any(|w| w.contains("REWIND_UNAVAILABLE_DEGRADED")));

    let refused = bridge_deg
        .run_turn_with_options(
            "s-deg",
            "r-2",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "again",
            rewind_to("u-deg-1", "summary"),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(refused, Err(ProviderError::CapabilityUnsupported { .. })), "a rewind must fail with its reason");
}

#[test]
fn a_bridge_with_the_tail_strip_switched_off_does_not_offer_it() {
    let mut config = ClaudeBridgeConfig::default();
    config.enable_thinking_tail_strip = false;
    assert!(!ClaudeBridge::new(config).capabilities().can_tail_strip_thinking);
}

#[tokio::test]
async fn no_transport_selfcheck_degrades_explicitly_and_blocks_turns() {
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        if req["op"].as_str() == Some("initialize") {
            emit(json!({
                "type": "response",
                "id": req["id"].clone(),
                "ok": true,
                "result": {
                    "state": "Idle",
                    "preferred_transport": "none",
                    "capabilities": {},
                    "selfcheck": {
                        "sdk": { "available": false, "resume_session_at_supported": false, "error": "sdk not installed" },
                        "cli": { "available": false, "resume_session_at_supported": false, "error": "claude cli missing" },
                        "rewind_available": false,
                        "preferred_transport": "none",
                        "can_tail_strip_thinking": false,
                        "warnings": []
                    }
                }
            }));
        }
    })));
    let mut cfg = ClaudeBridgeConfig::default();
    cfg.bridge_script = Some(PathBuf::from("fake_main.mjs"));
    let bridge = ClaudeBridge::with_runner(cfg, runner);
    let rep = bridge.startup_self_check().await;
    assert!(!rep.available);
    assert!(!rep.rewind_available);
    assert!(!rep.can_tail_strip_thinking);
    let err_msg = rep.error.clone().unwrap_or_default();
    assert!(err_msg.contains("No Claude transport available"), "{err_msg}");
    assert!(err_msg.contains("sdk not installed") && err_msg.contains("claude cli missing"), "{err_msg}");
    assert!(rep.warnings.iter().any(|w| w.code == "NO_TRANSPORT_AVAILABLE"));

    let turn = bridge
        .run_turn(
            "sess-none",
            "run-none",
            "haiku",
            std::env::temp_dir().to_string_lossy().into_owned(),
            vec!["sys".to_owned()],
            "hi",
            None,
            ThinkingLevel::Low,
            CancellationToken::new(),
        )
        .await;
    match turn {
        Err(ProviderError::CapabilityUnsupported { .. }) => {}
        Err(other) => panic!("expected CapabilityUnsupported, got {other:?}"),
        Ok(_) => panic!("turn must fail explicitly when no transport is available"),
    }
}
