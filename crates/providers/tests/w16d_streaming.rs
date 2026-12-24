//! Claude 增量文本与最终快照去重 / Claude partial-text and final-snapshot deduplication.
use harness_providers::claude_bridge::ClaudeStreamParser;
use harness_types::{BackendEvent, ModelEvent};
use serde_json::json;
#[test]
fn partial_text_arrives_before_completion_without_duplicate_final_text() {
    let mut parser = ClaudeStreamParser::new();
    let frame = |event| json!({"type":"event","event":"stream_message","data":{"type":"stream_event","event":event}});
    parser.feed_value(&frame(json!({"type":"message_start"})));
    let first = parser
        .feed_value(&frame(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你"}})));
    assert!(matches!(&first[0],Ok(BackendEvent::Model(ModelEvent::TextDelta{text})) if text=="你"));
    let second = parser
        .feed_value(&frame(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"好"}})));
    assert!(matches!(&second[0],Ok(BackendEvent::Model(ModelEvent::TextDelta{text})) if text=="好"));
    let full=parser.feed_value(&json!({"type":"event","event":"stream_message","data":{"type":"assistant","session_id":"fixture","uuid":"safe","message":{"content":[{"type":"text","text":"你好"}]}}}));
    assert!(!full.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { .. })))));
    parser.feed_value(&frame(json!({"type":"message_start"})));
    let next=parser.feed_value(&json!({"type":"event","event":"stream_message","data":{"type":"assistant","uuid":"next","message":{"content":[{"type":"text","text":"new message"}]}}}));
    assert!(next
        .iter()
        .any(|e| matches!(e,Ok(BackendEvent::Model(ModelEvent::TextDelta{text})) if text=="new message")));
}
#[test]
fn r2_compacted_snapshot_indices_and_replayed_native_message_do_not_duplicate_text() {
    let mut p = ClaudeStreamParser::new();
    let mut text = String::new();
    let frames = vec![
        json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"native-1"}}}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"text":"hello"}}}),
        json!({"type":"assistant","uuid":"snapshot-1","message":{"id":"native-1","content":[{"type":"text","text":"hello"}]}}),
        json!({"type":"assistant","uuid":"snapshot-replay","message":{"id":"native-1","content":[{"type":"text","text":"hello"}]}}),
        json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"native-2"}}}),
        json!({"type":"assistant","uuid":"snapshot-2","message":{"id":"native-2","content":[{"type":"text","text":"hello"}]}}),
    ];
    for f in frames {
        for e in p.feed_value(&f) {
            if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text: chunk })) = e {
                text.push_str(&chunk);
            }
        }
    }
    assert_eq!(text, "hellohello", "deduplicate snapshots, not legitimate repeated text in different messages");
}
#[test]
fn r2_growing_and_delayed_snapshots_do_not_repeat_already_emitted_prefix() {
    let mut parser = ClaudeStreamParser::new();
    let mut text = String::new();
    for f in [
        json!({"type":"assistant","message":{"id":"one","content":[{"type":"text","text":"hello"}]}}),
        json!({"type":"assistant","message":{"id":"one","content":[{"type":"text","text":"hello world"}]}}),
        json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"two"}}}),
        json!({"type":"assistant","message":{"id":"one","content":[{"type":"text","text":"hello world"}]}}),
    ] {
        for item in parser.feed_value(&f) {
            if let Ok(BackendEvent::Model(ModelEvent::TextDelta { text: chunk })) = item {
                text.push_str(&chunk);
            }
        }
    }
    assert_eq!(text, "hello world");
}

#[test]
fn e_thinking_then_text_sdk_frames_emit_once_and_capture_actual_model() {
    let mut p = ClaudeStreamParser::new();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut actual = Vec::new();
    for frame in [
        json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"native-thinking","model":"claude-haiku-5-5"}}}),
        json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"consider"}}}),
        json!({"type":"stream_event","event":{"type":"content_block_stop","index":0}}),
        json!({"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hello"}}}),
        json!({"type":"assistant","message":{"id":"native-thinking","model":"claude-haiku-5-5","content":[{"type":"text","text":"hello"}]}}),
        json!({"type":"result","is_error":false,"modelUsage":{"claude-haiku-5-5":{"inputTokens":1}}}),
    ] {
        for item in p.feed_value(&frame) {
            match item {
                Ok(BackendEvent::Model(ModelEvent::TextDelta { text: chunk })) => text.push_str(&chunk),
                Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text: chunk })) => reasoning.push_str(&chunk),
                Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "actual_model" => {
                    actual.push(item.payload["model"].clone())
                }
                _ => {}
            }
        }
    }
    assert_eq!(text, "hello");
    assert_eq!(reasoning, "consider");
    assert!(actual.iter().all(|m| m == "claude-haiku-5-5"));
    assert!(!actual.is_empty());
}
