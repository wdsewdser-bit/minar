use std::io::{BufRead, BufReader, PipeReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::process::{redact_claude_stderr_line, BridgeOutputFrame, BridgeProcessClient};
use super::*;
use harness_types::{BackendEvent, ModelEvent};
use serde_json::json;
mod review_tests {
    use super::*;

    #[test]
    fn stderr_redaction_strips_both_api_key_and_oauth_token() {
        let line = "err key=sk-ant-secret-123 oauth=sk-ant-oat01-token-999 done";
        let safe = redact_claude_stderr_line(line, Some("sk-ant-secret-123"), Some("sk-ant-oat01-token-999"));
        assert_eq!(safe, "err key=[REDACTED] oauth=[REDACTED] done");
        assert!(!safe.contains("sk-ant-secret-123"));
        assert!(!safe.contains("sk-ant-oat01-token-999"));
    }

    #[test]
    fn effective_claude_config_dir_honors_extra_env() {
        let mut cfg = ClaudeBridgeConfig::default();
        cfg.extra_env.push(("CLAUDE_CONFIG_DIR".to_owned(), "/tmp/custom-claude".to_owned()));
        assert_eq!(cfg.effective_claude_config_dir(), Some(Path::new("/tmp/custom-claude")));
        cfg.claude_config_dir = Some(PathBuf::from("/tmp/explicit-claude"));
        assert_eq!(cfg.effective_claude_config_dir(), Some(Path::new("/tmp/explicit-claude")));
    }

    #[test]
    fn thinking_block_dedup_prevents_duplicate_reasoning_across_stream_and_snapshots() {
        let mut parser = ClaudeStreamParser::new();
        let events1 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": { "type": "message_start", "message": { "id": "msg-think-1", "usage": {} } }
        }));
        assert!(events1.iter().all(|e| !matches!(e, Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { .. })))));
        let events2 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": { "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": "Step 1" } }
        }));
        assert_eq!(events2.len(), 1);
        // Snapshot with compacted index (1 instead of 0) and extended text should emit ONLY the suffix.
        let events3 = parser.feed_value(&json!({
            "type": "assistant",
            "message": {
                "id": "msg-think-1",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "thinking", "thinking": "Step 1. Step 2" }
                ]
            }
        }));
        let reasoning3: Vec<String> = events3
            .into_iter()
            .filter_map(|e| match e {
                Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning3, vec![". Step 2".to_owned()]);
        // Duplicate assistant snapshot emits ZERO additional ReasoningDelta.
        let events4 = parser.feed_value(&json!({
            "type": "assistant",
            "message": {
                "id": "msg-think-1",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "thinking", "thinking": "Step 1. Step 2", "signature": "sig1" }
                ]
            }
        }));
        let reasoning4: Vec<String> = events4
            .into_iter()
            .filter_map(|e| match e {
                Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text),
                _ => None,
            })
            .collect();
        assert!(reasoning4.is_empty());
    }

    #[test]
    fn stale_turn_cannot_replace_or_clear_another_owners_channel() {
        let client = BridgeProcessClient {
            stdin: std::sync::mpsc::channel().0,
            pending_rpcs: Arc::default(),
            active_turn_tx: Arc::new(Mutex::new(None)),
            kill_fn: Arc::new(|| {}),
            kills: Default::default(),
            closed: Arc::new(AtomicBool::new(false)),
            req_seq: AtomicU64::new(1),
            detached: AtomicBool::new(false),
            terminated: Mutex::new(false),
        };
        let (old, _rx) = client.install_turn_channel().unwrap();
        assert!(client.install_turn_channel().is_err());
        client.clear_turn_channel(old);
        let (new, mut rx) = client.install_turn_channel().unwrap();
        client.clear_turn_channel(old);
        assert!(client.install_turn_channel().is_err());
        client
            .active_turn_tx
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .1
            .send(BridgeOutputFrame::Event(json!({"event":"still_owned"})))
            .unwrap();
        assert!(matches!(rx.try_recv(), Ok(BridgeOutputFrame::Event(_))));
        client.clear_turn_channel(new);
        assert!(client.install_turn_channel().is_ok());
    }

    /// A client on real pipes that nobody reads yet. The kill closes them, as the end of the process does.
    fn piped_client() -> (Arc<BridgeProcessClient>, Arc<Mutex<Option<PipeReader>>>) {
        let (requests, stdin) = std::io::pipe().unwrap();
        let (stdout, replies) = std::io::pipe().unwrap();
        let requests = Arc::new(Mutex::new(Some(requests)));
        let (killed_requests, replies) = (Arc::clone(&requests), Mutex::new(Some(replies)));
        let kill = move || {
            killed_requests.lock().unwrap().take();
            replies.lock().unwrap().take();
        };
        let spawned = SpawnedClaudeBridge { stdin: Box::new(stdin), stdout: Box::new(stdout), kill: Arc::new(kill) };
        (BridgeProcessClient::start(spawned, Arc::default(), Default::default()), requests)
    }

    #[tokio::test]
    async fn shutdown_waits_for_the_kill_of_a_process_that_was_dropped() {
        let bridge = ClaudeBridge::new(ClaudeBridgeConfig::default());
        let gone = Arc::new(AtomicBool::new(false));
        let killed = Arc::clone(&gone);
        let kill = move || {
            std::thread::sleep(Duration::from_millis(200));
            killed.store(true, Ordering::Release);
        };
        let spawned = SpawnedClaudeBridge {
            stdin: Box::new(std::io::sink()),
            stdout: Box::new(std::io::empty()),
            kill: Arc::new(kill),
        };
        drop(BridgeProcessClient::start(spawned, Arc::default(), bridge.kills.clone()));
        bridge.shutdown(Duration::ZERO).await;
        assert!(gone.load(Ordering::Acquire), "the service would exit and leave the process behind");
    }

    fn large_turn() -> serde_json::Value {
        json!({ "prompt": "x".repeat(1 << 20) }) // fits into no pipe buffer
    }

    #[tokio::test]
    async fn a_request_times_out_when_the_bridge_stops_reading() {
        let (client, unread) = piped_client();
        // A write that blocks the runtime ends here with another error, so the test fails instead of hanging.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            unread.lock().unwrap().take();
        });
        let error = client.call_rpc("send_turn", large_turn(), Duration::from_millis(50)).await.unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert!(client.pending_rpcs.lock().unwrap().is_empty());
        client.kill().await;
    }

    #[tokio::test]
    async fn a_request_whose_caller_left_is_neither_pending_nor_sent() {
        let (client, unread) = piped_client();
        let blocked = Arc::clone(&client);
        let turn =
            tokio::spawn(async move { blocked.call_rpc("send_turn", large_turn(), Duration::from_secs(30)).await });
        tokio::task::yield_now().await;
        let steer = client.call_rpc("steer", json!({ "content": "too late" }), Duration::from_secs(30));
        assert!(tokio::time::timeout(Duration::from_millis(20), steer).await.is_err());
        assert_eq!(client.pending_rpcs.lock().unwrap().len(), 1, "only the turn is still waiting");

        let mut lines = BufReader::new(unread.lock().unwrap().take().unwrap()).lines();
        let usage = client.call_rpc("usage", json!({}), Duration::from_millis(50));
        let ops = std::thread::spawn(move || {
            [(); 2].map(|_| {
                let request: serde_json::Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
                request["op"].as_str().unwrap().to_owned()
            })
        });
        assert!(usage.await.is_err());
        assert_eq!(ops.join().unwrap(), ["send_turn", "usage"]);
        client.kill().await;
        assert!(turn.await.unwrap().is_err());
    }

    #[test]
    fn empty_thinking_deltas_emit_progress_not_empty_reasoning_and_reset_on_message_start() {
        let mut parser = ClaudeStreamParser::new();
        // Start message 1
        let _ = parser.feed_value(&json!({
            "type": "stream_event",
            "event": { "type": "message_start", "message": { "id": "msg-1", "model": "claude-opus-5-5" } }
        }));
        // Claude 2.1.348 sends system.thinking_tokens followed by empty thinking_delta
        let e1 = parser.feed_value(&json!({
            "type": "system",
            "subtype": "thinking_tokens",
            "estimated_tokens": 50,
            "estimated_tokens_delta": 50
        }));
        assert!(e1
            .iter()
            .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ThinkingProgress { estimated_tokens: 50 })))));

        let e2 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "", "estimated_tokens": 50 }
            }
        }));
        // Must NOT emit empty ReasoningDelta or double-count ThinkingProgress
        assert!(e2.is_empty(), "empty thinking_delta after system.thinking_tokens should emit nothing: {e2:?}");

        let e3 = parser.feed_value(&json!({
            "type": "system",
            "subtype": "thinking_tokens",
            "estimated_tokens": 180,
            "estimated_tokens_delta": 130
        }));
        assert!(e3
            .iter()
            .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ThinkingProgress { estimated_tokens: 180 })))));

        // Non-empty thinking_delta still streams ReasoningDelta immediately
        let e4 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "Summary arrives.", "estimated_tokens": null }
            }
        }));
        assert!(e4.iter().any(
            |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) if text == "Summary arrives.")
        ));

        // Next message_start resets fallback state; empty thinking_delta without system.thinking_tokens accumulates
        // delta
        let _ = parser.feed_value(&json!({
            "type": "stream_event",
            "event": { "type": "message_start", "message": { "id": "msg-2", "model": "claude-opus-5-5" } }
        }));
        let e5 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "", "estimated_tokens": 40 }
            }
        }));
        assert!(e5
            .iter()
            .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ThinkingProgress { estimated_tokens: 40 })))));
        assert!(e5.iter().all(|e| !matches!(e, Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { .. })))));
        let e6 = parser.feed_value(&json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "", "estimated_tokens": 60 }
            }
        }));
        assert!(e6
            .iter()
            .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ThinkingProgress { estimated_tokens: 100 })))));
    }
}
