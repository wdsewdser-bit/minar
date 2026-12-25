//! From the output of `agy` to the events of a turn.

use harness_providers::agy_bridge::{parse_agy_usage_json, AgyStreamParser};
use harness_types::{BackendEvent, ModelEvent};
use serde_json::{json, Value};

use super::scripted_agy::read_fixture;
use crate::support::turn_events::usage;

#[test]
fn recorded_turns_give_text_thinking_and_the_usage_of_both_buckets() {
    let lean = read_fixture("sanitized/01-lean.jsonl");
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let mut events = Vec::new();
    for line in lean.lines() {
        events.extend(parser.feed_line(line));
    }
    assert!(events
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref }) if backend_checkpoint_ref == "f7d5bff2-cdc9-4057-a260-84f0e83f7aef")));
    assert!(events
        .iter()
        .any(|e| matches!(e, Ok(BackendEvent::Model(ModelEvent::TextDelta { text })) if text == "OK.")));
    let usage = events
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");
    assert_eq!(usage.input_tokens, 415);
    assert_eq!(usage.output_tokens, 43);
    assert_eq!(usage.reasoning_tokens, Some(37));
    assert!(!usage.cache_write_known, "AGY cache_write must be unknown");
    assert_eq!(usage.quota_bucket_id.as_ref().map(|b| b.as_str()), Some("agy:gemini"));
    assert!(events.iter().any(|e| matches!(
        e,
        Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, .. })) if finish_reason == "stop"
    )));

    // Argon model maps to agy:argon
    let think = read_fixture("sanitized/01-think-t1.jsonl");
    let mut argon_parser = AgyStreamParser::new("gemini-4-argon-medium", "1.5.9", None);
    let mut argon_events = Vec::new();
    for line in think.lines() {
        argon_events.extend(argon_parser.feed_line(line));
    }
    let argon_usage = argon_events
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => Some(usage.clone()),
            _ => None,
        })
        .expect("argon usage");
    assert_eq!(argon_usage.reasoning_tokens, Some(306));
    assert_eq!(argon_usage.quota_bucket_id.as_ref().map(|b| b.as_str()), Some("agy:argon"));
}

#[test]
fn maps_call_id_and_restores_call_mcp_tool_for_harness_and_other_servers() {
    // 1. Real w14d/q4-mcp-skip fixture (ServerName: "ptc")
    let q4 = read_fixture("w14d/q4-mcp-skip.jsonl");
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let mut events = Vec::new();
    for line in q4.lines() {
        events.extend(parser.feed_line(line));
    }
    let tc = events
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, name, input })) => {
                Some((call_id.clone(), name.clone(), input.clone()))
            }
            _ => None,
        })
        .expect("tool call");
    assert_eq!(tc.0.as_str(), "100c264e-2b69-4918-93cc-2a2678974eab:2");
    assert_eq!(tc.1, "ptc/run_code");
    assert!(tc.2.get("code").is_some());

    // 2. Harness MCP server call restores to direct harness tool name ("write")
    let mut h_parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let line = serde_json::to_string(&json!({
        "event": "step_update",
        "step_update": {
            "conversation_id": "conv-abc",
            "step_index": 7,
            "state": "ACTIVE",
            "step_type": "tool",
            "tool_name": "call_mcp_tool",
            "tool_info": {
                "name": "call_mcp_tool",
                "parameters": {
                    "ServerName": "harness",
                    "ToolName": "write",
                    "Arguments": { "path": "foo.txt", "content": "bar" }
                }
            }
        }
    }))
    .unwrap();
    let evs = h_parser.feed_line(&line);
    let restored = evs
        .iter()
        .find_map(|e| match e {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, name, input })) => {
                Some((call_id.as_str().to_owned(), name.clone(), input.clone()))
            }
            _ => None,
        })
        .expect("restored harness tool call");
    assert_eq!(restored.0, "conv-abc:7");
    assert_eq!(restored.1, "write");
    assert_eq!(restored.2, json!({ "path": "foo.txt", "content": "bar" }));
}

#[test]
fn reports_denied_actions_and_tolerates_unknown_events() {
    for rel in ["w14c/p2-cmd-default.jsonl", "w14c/p3-deny.jsonl", "w14d/q3-mcp-noskip.jsonl"] {
        let raw = read_fixture(rel);
        let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
        let mut events = Vec::new();
        for line in raw.lines() {
            events.extend(parser.feed_line(line));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(BackendEvent::Warning { message }) if message.contains("DENIED_ACTIONS"))),
            "expected DENIED_ACTIONS warning for {rel}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                Ok(BackendEvent::Model(ModelEvent::Finished { finish_reason, native_finish_reason }))
                    if finish_reason == "denied" && native_finish_reason.as_deref() == Some("denied_actions")
            )),
            "expected denied finish for {rel}"
        );
    }

    // Unknown event & unknown step_type are tolerantly ignored
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    assert!(parser.feed_line(r#"{"event":"future_telemetry","foo":123}"#).is_empty());
    let evs = parser.feed_line(
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":1,"state":"DONE","step_type":"future_step"}}"#,
    );
    assert!(matches!(
        evs.first(),
        Some(Ok(BackendEvent::CheckpointCaptured { backend_checkpoint_ref })) if backend_checkpoint_ref == "c1"
    ));
}

#[test]
fn a_failed_turn_tells_its_usage_unless_the_summary_is_empty() {
    let failed_with = |summary: Value| {
        let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
        let result = json!({"conversation_id": "c", "status": "ERROR", "error": "went wrong", "usage": summary});
        let events = parser.feed_line(&json!({"event": "result", "result": result}).to_string());
        assert!(matches!(events.last(), Some(Err(_))), "{events:?}");
        usage(&events).iter().map(|usage| (usage.input_tokens, usage.output_tokens)).collect::<Vec<_>>()
    };
    assert_eq!(failed_with(json!({"input_tokens": 90, "output_tokens": 5})), [(90, 5)]);
    // These would take the place of what the requests of the turn have told.
    assert_eq!(failed_with(json!({"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0})), []);
    assert_eq!(failed_with(Value::Null), []);
}

#[test]
fn detects_schema_drift_with_2kb_sample_and_agy_version() {
    // Case 1: exit 0 without result (e.g. truncated stream)
    let big_pad = "Z".repeat(4096);
    let mut p1 = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9-test", None);
    p1.feed_line(&format!(r#"{{"event":"init","conversation_id":"conv-drift","pad":"{big_pad}"}}"#));
    let tail = p1.finish_on_exit(Some(0), false, "");
    let err = tail.into_iter().find_map(Result::err).expect("expected SCHEMA_DRIFT error");
    let msg = err.to_string();
    assert!(msg.contains("SCHEMA_DRIFT"), "msg={msg}");
    assert!(msg.contains("1.5.9-test"), "msg={msg}");
    assert!(msg.contains("result"), "msg={msg}");
    let sample_part = msg.split("sample=").nth(1).unwrap_or("");
    assert!(sample_part.len() <= 2048, "sample exceeded 2KB: {}", sample_part.len());

    // Case 2: exit 0 with result that lacks init/conversation_id
    let mut p2 = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9-test", None);
    p2.feed_line(r#"{"event":"result","result":{"conversation_id":"","status":"SUCCESS","response":"hi"}}"#);
    let tail2 = p2.finish_on_exit(Some(0), false, "");
    let err2 = tail2.into_iter().find_map(Result::err).expect("expected SCHEMA_DRIFT for missing init/conversation_id");
    assert!(err2.to_string().contains("SCHEMA_DRIFT"));
    assert!(err2.to_string().contains("init/conversation_id"));
}

#[test]
fn parses_usage_fixture_into_gemini_and_argon_buckets() {
    let raw = read_fixture("w14p/usage.json");
    let snap = parse_agy_usage_json(&raw).expect("parse usage.json");
    assert_eq!(snap.gemini.bucket_id.as_str(), "agy:gemini");
    let g_5h = snap.gemini.five_hour.as_ref().expect("gemini 5h");
    assert!((g_5h.remaining_fraction - 0.7535403370857239).abs() < 1e-6);
    assert_eq!(g_5h.reset_time, "2026-11-16T02:03:19Z");
    let g_wk = snap.gemini.weekly.as_ref().expect("gemini weekly");
    assert!((g_wk.remaining_fraction - 0.4871891140937805).abs() < 1e-6);
    assert_eq!(g_wk.reset_time, "2026-11-22T11:03:19Z");

    assert_eq!(snap.argon.bucket_id.as_str(), "agy:argon");
    let a_wk = snap.argon.weekly.as_ref().expect("argon weekly");
    assert!((a_wk.remaining_fraction - 0.28697025775909424).abs() < 1e-6);
    assert_eq!(a_wk.reset_time, "2026-11-22T10:00:02Z");
}
