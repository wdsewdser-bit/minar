use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};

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
            stdin: Mutex::new(Box::new(std::io::sink())),
            pending_rpcs: Arc::new(Mutex::new(HashMap::new())),
            active_turn_tx: Arc::new(Mutex::new(None)),
            kill_fn: Arc::new(|| {}),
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

        // Next message_start resets fallback state; empty thinking_delta without system.thinking_tokens accumulates delta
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
