use super::*;
use serde_json::json;

fn begin(id: &str) -> Value {
    json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": id}}})
}

fn piece(text: &str) -> Value {
    json!({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"text": text}}})
}

fn snapshot(id: &str, text: &str) -> Value {
    json!({"type": "assistant", "uuid": format!("uuid-{id}"), "message": {"id": id, "content": [{"type": "text", "text": text}]}})
}

/// What the reader sees of a frame: the text and the thinking.
fn shown(parser: &mut ClaudeStreamParser, frame: Value) -> String {
    let mut shown = String::new();
    for event in parser.feed_value(&frame) {
        if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text } | ModelEvent::ReasoningDelta { text })) = event {
            shown += &text;
        }
    }
    shown
}

#[test]
fn a_snapshot_repeats_nothing_of_the_latest_messages_and_older_text_is_not_kept() {
    let mut parser = ClaudeStreamParser::new();
    let think = json!({"type": "content_block_delta", "index": 1, "delta": {"thinking": "Hm"}});
    for n in 0..20 {
        let id = format!("m{n}");
        assert_eq!(shown(&mut parser, begin(&id)), "");
        assert_eq!(shown(&mut parser, piece("Hello")), "Hello");
        assert_eq!(shown(&mut parser, json!({"type": "stream_event", "event": think})), "Hm");
        assert_eq!(shown(&mut parser, snapshot(&id, "Hello")), "");
        let thought = json!({"id": id, "content": [{"type": "thinking", "thinking": "Hm"}]});
        assert_eq!(shown(&mut parser, json!({"type": "assistant", "message": thought})), "");
    }
    assert_eq!((parser.streamed_text.len(), parser.snapshot_text.len()), (8, 8));
    assert_eq!((parser.streamed_thinking.len(), parser.snapshot_thinking.len()), (8, 8));
    for n in 12..20 {
        assert_eq!(shown(&mut parser, snapshot(&format!("m{n}"), "Hello you")), " you");
    }
}

#[test]
fn the_message_that_is_being_written_stays_whatever_else_arrives() {
    let mut parser = ClaudeStreamParser::new();
    shown(&mut parser, begin("long"));
    shown(&mut parser, piece("Hello"));
    for n in 0..20 {
        assert_eq!(shown(&mut parser, snapshot(&format!("other-{n}"), "Aside")), "Aside");
    }
    assert_eq!(shown(&mut parser, snapshot("long", "Hello")), "");
    assert!(parser.snapshot_text.len() <= 8, "{}", parser.snapshot_text.len());
}

#[test]
fn a_snapshot_without_its_thinking_does_not_make_the_thinking_new_again() {
    let mut parser = ClaudeStreamParser::new();
    let thinking = |text: &str| {
        let block = json!({"type": "thinking", "thinking": text, "signature": "s"});
        json!({"type": "assistant", "message": {"id": "m", "content": [block]}})
    };
    assert_eq!(shown(&mut parser, thinking("Let me look.")), "Let me look.");
    assert_eq!(shown(&mut parser, thinking("")), "");
    assert_eq!(shown(&mut parser, thinking("Let me look.")), "");
}

#[test]
fn messages_without_an_id_are_told_apart() {
    let mut parser = ClaudeStreamParser::new();
    let block = json!({"type": "thinking", "thinking": "Let me look."});
    for _ in 0..2 {
        shown(&mut parser, json!({"type": "stream_event", "event": {"type": "message_start"}}));
        let answer = json!({"type": "assistant", "message": {"content": [block]}});
        assert_eq!(shown(&mut parser, answer), "Let me look.");
    }
}

#[test]
fn every_safe_anchor_is_handed_out_once() {
    let mut parser = ClaudeStreamParser::new();
    parser.feed_value(&snapshot("a", "one"));
    parser.feed_value(&snapshot("b", "two"));
    assert_eq!(parser.take_new_anchors(), ["uuid-a", "uuid-b"]);
    parser.feed_value(&snapshot("b", "two"));
    assert!(parser.take_new_anchors().is_empty());
    parser.feed_value(&json!({"type": "event", "event": "window_handoff", "data": {"session_id": "next"}}));
    assert!(parser.take_new_anchors().is_empty(), "the anchors of the old window do not exist in the new one");
    parser.feed_value(&snapshot("c", "three"));
    assert_eq!(parser.take_new_anchors(), ["uuid-c"]);
}

#[test]
fn pieces_of_text_say_nothing_new_about_the_session() {
    let bridge = |event: &str, data: Value| json!({"type": "event", "event": event, "data": data});
    let of_session = |id: &str, mut frame: Value| {
        frame["session_id"] = json!(id);
        frame
    };
    let mut parser = ClaudeStreamParser::new();
    assert!(parser.take_session_change(), "nobody has looked at it yet");
    for (frame, changed) in [
        (begin("m"), false),
        (of_session("native", piece("Hel")), true),
        (of_session("native", piece("lo")), false),
        (of_session("native", snapshot("m", "Hello")), true),
        (json!({"type": "result", "session_id": "native", "is_error": false}), false),
        (of_session("other", piece("!")), true),
        (bridge("warning", json!({"code": "TAIL_STRIP_CACHE_MISS_DEGRADED"})), true),
        (bridge("warning", json!({"code": "TAIL_STRIP_RESTORED"})), true),
        (bridge("warning", json!({"code": "OTHER"})), false),
        (bridge("window_handoff", json!({"session_id": "next"})), true),
        (bridge("turn_completed", json!({"last_assistant_uuid": "u"})), true),
        (bridge("turn_completed", json!({"safe_rewind_anchor": "u"})), true),
        (bridge("turn_completed", json!({"tail_strip_guard": {"strikes": 1, "cooldown_turns_remaining": 2}})), true),
    ] {
        parser.feed_value(&frame);
        assert_eq!(parser.take_session_change(), changed, "{frame}");
    }
}

#[test]
fn the_parser_of_an_older_server_goes_on_in_this_one() {
    let mut old = ClaudeStreamParser::new();
    for frame in [begin("m"), piece("Hello"), snapshot("m", "Hello")] {
        old.feed_value(&frame);
    }
    old.take_session_change();
    old.take_new_anchors();
    let mut batch = serde_json::to_value(&old).unwrap();
    for added_in_1_0 in ["recent_messages", "messages_begun"] {
        assert!(batch.as_object_mut().unwrap().remove(added_in_1_0).is_some());
    }
    let mut new: ClaudeStreamParser = serde_json::from_value(batch).unwrap();
    assert!(new.take_session_change(), "this server knows nothing of the session yet");
    assert_eq!(new.take_new_anchors(), ["uuid-m"]);
    assert_eq!(shown(&mut new, snapshot("m", "Hello you")), " you");
    for n in 0..20 {
        shown(&mut new, begin(&format!("next-{n}")));
        shown(&mut new, piece("Hello"));
    }
    assert_eq!((new.streamed_text.len(), new.snapshot_text.len()), (8, 0));
}

#[test]
fn claude_usage_exhaustion_is_rate_limited_and_preserves_reset_detail() {
    for detail in [
        "You've hit your 5-hour limit · resets 4:20am (Asia/Singapore) · out of usage credits",
        "Usage limit reached. Resets at 4:20am (Asia/Singapore)",
    ] {
        assert!(matches!(classify_claude_error(detail, false),
            ProviderError::RateLimited { message, .. } if message == detail));
    }
    assert!(matches!(classify_claude_error("connection lost", false), ProviderError::Transport { .. }));
}

#[test]
fn claude_keepalive_rpc_rate_limit_keeps_provider_reset() {
    // BridgeProcessClient maps failed cache_keepalive RPCs using this same classifier.
    let detail =
        r#"[KEEPALIVE_FAILED] API Error: 429 {"type":"error","error":{"type":"rate_limit_error","reset_at_ms":46000}}"#;
    let ProviderError::RateLimited { message, retry_after_ms } = classify_claude_error(detail, false) else {
        panic!("SDK rate limit was not typed");
    };
    assert_eq!(retry_after_ms, None);
    assert_eq!(crate::quota_reset_from_message(&message, 1000), Some(46_000));
    assert!(matches!(
        classify_claude_error("[KEEPALIVE_FAILED] Ephemeral query failed or ended without result", false),
        ProviderError::Transport { .. }
    ));
}

#[test]
fn claude_overload_takes_precedence_over_rate_limit_text() {
    for detail in [r#"API Error: 429 {"type":"overloaded_error"}"#, "HTTP 529: Overloaded"] {
        assert!(matches!(classify_claude_error(detail, false),
            ProviderError::Transport { message, retryable: true } if message == detail));
    }
    assert!(matches!(classify_claude_error("API Error: 429 insufficient_quota", false),
        ProviderError::RateLimited { message, .. } if message.contains("insufficient_quota")));
}

#[test]
fn thinking_is_sent_once_whether_it_comes_in_pieces_or_in_snapshots() {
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
fn hidden_thinking_shows_its_progress_and_no_empty_text() {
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
