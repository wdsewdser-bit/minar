//! From the frames of the bridge to the events of a turn.

use std::sync::Arc;

use harness_providers::claude_bridge::{ClaudeBridge, ClaudeStreamParser, ClaudeTurnOptions};
use harness_types::{BackendEvent, ModelEvent, ProviderError};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::scripted_bridge::{accept, answer_init, bridge_config, drain, finish_turn, read_fixture, ScriptedBridge};

#[test]
fn recorded_turns_give_text_tools_usage_and_safe_anchors() {
    // 1. Simple text turn fixture (07-rw-t1.jsonl)
    let rw1 = read_fixture("sanitized/07-rw-t1.jsonl");
    let mut p1 = ClaudeStreamParser::new();
    let mut evs1 = Vec::new();
    for line in rw1.lines() {
        evs1.extend(p1.feed_line(line));
    }
    assert_eq!(p1.claude_session_id(), Some("3f51934c-30cf-4a74-bff0-5a820b22a3b7"));
    assert_eq!(p1.safe_rewind_anchor(), Some("a3fcc5b7-eae5-469f-ae82-56d7307eb297"));
    assert!(evs1.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "OK")));
    let u1 = evs1
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage in 07-rw-t1");
    assert_eq!(u1.input_tokens, 2);
    assert_eq!(u1.output_tokens, 4);
    assert_eq!(u1.cache_write_tokens, 7830);
    assert!(u1.cache_write_known);
    assert_eq!(u1.cache_write_1h_tokens, Some(7830));
    assert_eq!(u1.quota_bucket_id.as_ref().map(|q| q.as_str()), Some("claude:weekly"));
    assert!(evs1.iter().any(
        |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop")
    ));

    // 2. Tool use/result boundary fixture (12-tt-t1-tool.jsonl)
    // Ensure open tool_use UUID (cd29dc0a-...) is NOT captured as safe_rewind_anchor!
    let tt1 = read_fixture("sanitized/12-tt-t1-tool.jsonl");
    let mut p2 = ClaudeStreamParser::new();
    let mut evs2 = Vec::new();
    for line in tt1.lines() {
        evs2.extend(p2.feed_line(line));
    }
    assert!(
        !evs2.iter().any(|e| matches!(
            e,
            Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref })
            if backend_checkpoint_ref == "cd29dc0a-56cc-406c-82e8-bb2158e2443b"
        )),
        "unclosed tool_use assistant UUID must NEVER become a safe rewind anchor"
    );
    assert_eq!(p2.safe_rewind_anchor(), Some("794f9bef-3486-4eed-be38-fc153b679671"));
    assert!(evs2.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::ToolCall { .. })))));
    assert!(evs2.iter().any(
        |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "thinking")
    ));

    // 3. Thinking fixture (01-think-t1.jsonl)
    let th1 = read_fixture("sanitized/01-think-t1.jsonl");
    let mut p3 = ClaudeStreamParser::new();
    let mut evs3 = Vec::new();
    for line in th1.lines() {
        evs3.extend(p3.feed_line(line));
    }
    assert!(evs3.iter().any(
        |e| matches!(e, Ok(BackendEvent::Model(ModelEvent::NativeItemCaptured { item })) if item.kind == "thinking")
    ));
    assert_eq!(p3.safe_rewind_anchor(), Some("b28931f9-ead2-4b96-8d12-f3484aa99100"));
}

#[test]
fn parser_ignores_junk_and_eof_without_result_is_explicit() {
    let mut p = ClaudeStreamParser::new();
    for junk in
        ["", "   ", "not json at all", "[]", "42", "\"a string\"", r#"{"type":"event","event":"unknown_event"}"#]
    {
        assert!(p.feed_line(junk).is_empty(), "junk line must not emit: {junk:?}");
    }

    let partial = p.feed_line(
        r#"{"type":"assistant","session_id":"cs-eof","uuid":"u-eof","message":{"role":"assistant","content":[{"type":"text","text":"partial"}]}}"#,
    );
    assert!(partial
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "partial")));
    assert!(!partial.iter().any(|e| e.is_err()), "partial assistant message must not error: {partial:?}");
    assert!(!p.has_finished());

    let eof = p.finish_on_eof(None);
    assert!(matches!(
        eof.as_slice(),
        [Err(ProviderError::Transport { retryable: true, message })] if message.contains("ended unexpectedly")
    ));

    // A completed result finalizes quietly instead.
    let mut done = ClaudeStreamParser::new();
    let evs = done.feed_line(r#"{"type":"result","is_error":false,"result":"done","usage":{"input":1,"output":2}}"#);
    assert!(evs.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "done")));
    assert!(evs.iter().any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::Finished { .. })))));
    assert!(done.has_finished());
    assert!(done.finish_on_eof(None).is_empty());
}

#[tokio::test]
async fn an_api_error_reported_by_the_cli_is_a_warning_and_not_part_of_the_answer() {
    let runner = Arc::new(ScriptedBridge::new(Arc::new(|req, emit| {
        if req["op"] == "initialize" {
            answer_init(req, emit);
        } else if req["op"] == "send_turn" {
            accept(req, emit);
            emit(json!({"type":"event","event":"stream_message","data":{
                "type":"assistant","uuid":"cut","parent_tool_use_id":null,"error":"server_error",
                "message":{"id":"cut","model":"<synthetic>","content":[
                    {"type":"text","text":"API Error: Connection closed mid-response."}]}
            }}));
            finish_turn(emit, "after-cut");
        }
    })));
    let bridge = ClaudeBridge::with_runner(bridge_config(), runner);
    let stream = bridge
        .run_turn_with_options(
            "synthetic-error",
            "run",
            "haiku",
            ".",
            vec![],
            "go",
            ClaudeTurnOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let items = drain(stream).await;
    let answer: String = items
        .iter()
        .filter_map(|item| match item {
            Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(answer, "done");
    let warnings: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            Ok(BackendEvent::Warning { message }) => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(warnings, ["[CLAUDE_API_ERROR] API Error: Connection closed mid-response."]);
    assert!(items.iter().all(Result::is_ok), "a recovered request must not fail the turn");
}

#[test]
fn cache_miss_warning_and_summary_emit_exactly_one_warning_in_either_order() {
    let warning = json!({"type":"event","event":"warning","data":{"code":"TAIL_STRIP_CACHE_MISS_DEGRADED","message":"cache dropped"}});
    let summary = json!({"type":"event","event":"turn_completed","data":{"cache_check":{"degrade":true,"reason":"cache dropped"}}});
    for values in [[&warning, &summary], [&summary, &warning]] {
        let mut parser = ClaudeStreamParser::new();
        let items: Vec<_> = values.into_iter().flat_map(|v| parser.feed_value(v)).collect();
        assert_eq!(items.iter().filter(|i| matches!(i, Ok(BackendEvent::Warning {message}) if message.contains("TAIL_STRIP_CACHE_MISS_DEGRADED"))).count(), 1);
        assert!(parser.is_tail_strip_degraded());
        assert_eq!(parser.tail_strip_degrade_reason(), Some("cache dropped"));
    }
}

#[test]
fn split_thinking_entries_are_not_public_rewind_anchors() {
    let mut parser = ClaudeStreamParser::new();
    let items: Vec<_> =
        read_fixture("sanitized/12-tt-t1-tool.jsonl").lines().flat_map(|line| parser.feed_line(line)).collect();
    let anchors: Vec<_> = items
        .iter()
        .filter_map(|item| match item {
            Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) => Some(backend_checkpoint_ref.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(anchors, vec!["a4c863c7-1574-4b0a-a7ee-38653a2dc1a6", "794f9bef-3486-4eed-be38-fc153b679671"]);
    assert_eq!(parser.observed_safe_anchors(), anchors);
    for kind in ["thinking", "redacted_thinking"] {
        let items = parser.feed_value(&json!({"type":"assistant","uuid":"pure-tail",
            "message":{"content":[{"type":kind,"thinking":"hidden","data":"hidden"}]}}));
        assert!(!items.iter().any(|i| matches!(i, Ok(BackendEvent::CheckpointCaptured { .. }))));
        assert_eq!(parser.last_assistant_uuid(), Some("pure-tail"));
        assert_eq!(parser.safe_rewind_anchor(), Some("794f9bef-3486-4eed-be38-fc153b679671"));
    }
}

#[test]
fn hot_parser_checkpoint_does_not_repeat_the_previous_assistant_snapshot() {
    fn assistant(text: &str) -> Value {
        json!({"type":"assistant","session_id":"native-test","uuid":"turn-u",
            "message":{"id":"message-a","content":[{"type":"text","text":text}]}})
    }
    let mut old = ClaudeStreamParser::new().with_defer_finished(true);
    let texts = |events: Vec<Result<BackendEvent, ProviderError>>| -> String {
        events
            .into_iter()
            .filter_map(|e| match e.unwrap() {
                BackendEvent::Model(ModelEvent::TextDelta { text }) => Some(text),
                _ => None,
            })
            .collect()
    };
    assert_eq!(texts(old.feed_value(&assistant("prefix"))), "prefix");
    // Builds before 1.0 also wrote two lists that nothing read.
    let mut batch = serde_json::to_value(&old).unwrap();
    batch["partial_text_blocks"] = json!([0]);
    batch["partial_thinking_blocks"] = json!([]);
    let mut new: ClaudeStreamParser = serde_json::from_value(batch).unwrap();
    assert_eq!(new.claude_session_id(), old.claude_session_id());
    assert_eq!(texts(new.feed_value(&assistant("prefix"))), "");
    assert_eq!(texts(new.feed_value(&assistant("prefix suffix"))), " suffix");
}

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
fn compacted_snapshot_indices_and_replayed_messages_do_not_duplicate_text() {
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
fn growing_and_delayed_snapshots_do_not_repeat_the_text_already_sent() {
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
fn thinking_and_text_frames_are_sent_once_and_name_the_model_that_answered() {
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
