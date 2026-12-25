//! What a turn reports: usage, thinking, history.

use std::sync::Arc;
use std::time::Duration;

use harness_providers::agy_bridge::{transcript_file_path, AgyBridgeConfig, AgyStreamParser};
use harness_types::{BackendEvent, ModelEvent};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::scripted_agy::{bridge_in, read_fixture, rest, start, ScriptedAgy, ScriptedSpawn, ANSWERED};
use crate::support::temp_dir::TempDir;

// Usage totals, replay after a rate limit, resume after a restart, cleanup at exit

#[test]
fn multi_step_turn_keeps_result_usage_summary() {
    // A recorded turn: an agent_response before and after one tool call, and the totals of the turn in the result.
    let raw = read_fixture("w14d/q4-mcp-skip.jsonl");
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let mut usages = Vec::new();
    let mut partials = Vec::new();
    let mut snapshots = Vec::new();
    let mut cache_requests = Vec::new();
    for line in raw.lines() {
        for ev in parser.feed_line(line) {
            match ev {
                Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => usages.push(usage),
                Ok(BackendEvent::Model(ModelEvent::PartialUsage { usage })) => partials.push(usage),
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { input_tokens })) => {
                    snapshots.push(input_tokens);
                }
                Ok(BackendEvent::Model(ModelEvent::RequestCacheUsage { cache_read_tokens, cache_write_tokens })) => {
                    cache_requests.push((cache_read_tokens, cache_write_tokens))
                }
                _ => {}
            }
        }
    }
    assert_eq!(snapshots, vec![798, 1049], "per-step ContextSnapshot must reflect single-request input");
    assert_eq!(cache_requests, vec![(0, 0), (0, 0)]);
    assert_eq!(partials.len(), 2, "expected 2 cumulative PartialUsage checkpoints");
    assert_eq!(partials[0].input_tokens, 798);
    assert_eq!(partials[1].input_tokens, 1847);
    assert_eq!(usages.len(), 1, "only terminal result emits final ModelEvent::Usage");
    let last = &usages[0];
    assert_eq!(
        (last.input_tokens, last.output_tokens, last.reasoning_tokens),
        (1847, 185, Some(85)),
        "final usage must be the result summary"
    );
}

#[test]
fn multi_step_agy_turn_separates_context_snapshot_from_cumulative_result_usage() {
    let mut parser = AgyStreamParser::new("gemini-4-neon-high", "1.5.15", None);
    let lines = [
        json!({"event":"init","conversation_id":"conv-run5"}).to_string(),
        json!({"event":"step_update","step_update":{
            "conversation_id":"conv-run5","step_index":1,"step_type":"agent_response","state":"DONE",
            "usage":{"input_tokens":17427,"cache_read_tokens":0,"output_tokens":500}
        }})
        .to_string(),
        json!({"event":"step_update","step_update":{
            "conversation_id":"conv-run5","step_index":3,"step_type":"agent_response","state":"DONE",
            "usage":{"input_tokens":9500,"cache_read_tokens":108331,"output_tokens":800}
        }})
        .to_string(),
        json!({"event":"result","result":{
            "conversation_id":"conv-run5","status":"SUCCESS","response":"done",
            "usage":{"input_tokens":121915,"cache_read_tokens":994979,"output_tokens":26748}
        }})
        .to_string(),
    ];
    let mut snapshots = Vec::new();
    let mut final_usages = Vec::new();
    for line in &lines {
        for ev in parser.feed_line(line) {
            match ev {
                Ok(BackendEvent::Model(ModelEvent::ContextSnapshot { input_tokens })) => snapshots.push(input_tokens),
                Ok(BackendEvent::Model(ModelEvent::Usage { usage })) => final_usages.push(usage),
                _ => {}
            }
        }
    }
    assert_eq!(snapshots, vec![17_427, 117_831]);
    assert_eq!(final_usages.len(), 1);
    assert_eq!(final_usages[0].input_tokens, 121_915);
    assert_eq!(final_usages[0].cache_read_tokens, 994_979);
}

/// Only the transcript holds the thinking, and it is read in the background.
#[tokio::test]
async fn the_thinking_of_a_turn_comes_before_its_end_and_only_once() {
    let tmp = TempDir::new();
    let brain = tmp.join("brain");
    let runner = Arc::new(ScriptedAgy::new());
    let bridge = bridge_in(&tmp, &runner, AgyBridgeConfig { brain_dir: Some(brain.clone()), ..Default::default() });
    let init = r#"{"event":"init","conversation_id":"c"}"#;
    // The end comes before a look at the transcript, during one, and with the exit.
    let during =
        ScriptedSpawn { delay_between_lines: Duration::from_millis(5), ..ScriptedSpawn::exits(&[init, ANSWERED], 0) };
    let turns = [
        ("a new conversation", ScriptedSpawn::exits(&[init, ANSWERED], 0)),
        ("a resumed one", during),
        ("a crash", ScriptedSpawn::exits(&[], 2)),
    ];
    for (thought, script) in turns {
        runner.spawns.lock().unwrap().push_back(script);
        let transcript = transcript_file_path(&brain, "c");
        *runner.before_start.lock().unwrap() = Some(Box::new(move || {
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(transcript).unwrap();
            // So long that it takes a while to read. Like `agy`, each turn uses the same indexes again.
            let page = json!({"step_index": 0, "type": "TOOL_RESULT", "content": "x".repeat(4_000_000)});
            let answer = json!({"step_index": 1, "type": "PLANNER_RESPONSE", "thinking": thought});
            std::io::Write::write_all(&mut file, format!("{page}\n{answer}\n").as_bytes()).unwrap();
        }));
        let mut stream = start(&bridge, &tmp, None, &CancellationToken::new()).await;
        let events = rest(&mut stream).await;
        let thoughts = Vec::from_iter(events.iter().filter_map(|event| match event {
            Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => Some(text.as_str()),
            _ => None,
        }));
        assert_eq!(thoughts, [thought]);
        let end = events.last().unwrap();
        assert!(matches!(end, Err(_) | Ok(BackendEvent::Model(ModelEvent::Finished { .. }))), "{thought}: {end:?}");
    }
}

#[test]
fn agy_history_stays_the_same_after_a_soft_reject_and_a_hint() {
    let lines = vec![
        json!({"event": "init", "conversation_id": "conv-d4-restore-1"}).to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 1,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_code",
                "tool_info": {"parameters": {"code": "await h.write('x.txt', '1')"}}
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 1,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_code",
                "tool_info": {
                    "output": json!({
                        "status": "behavior_soft_reject",
                        "code": "BEHAVIOR_SOFT_REJECT",
                        "rule": "high_context_stall"
                    }).to_string()
                }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 2,
                "step_type": "tool",
                "state": "ACTIVE",
                "tool_name": "run_code",
                "tool_info": {"parameters": {"code": "return await h.read('a.txt')"}}
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 2,
                "step_type": "tool",
                "state": "DONE",
                "tool_name": "run_code",
                "tool_info": {
                    "output": json!({
                        "ok": true,
                        "value": {"lines": 1},
                        "_harness_hint": {"rule": "micro_hint_only", "phase": "warned"}
                    }).to_string()
                }
            }
        })
        .to_string(),
        json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "conv-d4-restore-1",
                "step_index": 3,
                "step_type": "agent_response",
                "state": "DONE",
                "text_delta": "done"
            }
        })
        .to_string(),
        json!({
            "event": "result",
            "result": {"conversation_id": "conv-d4-restore-1", "status": "SUCCESS", "response": "done"}
        })
        .to_string(),
    ];

    let replay = |raw_lines: &[String]| {
        let mut parser = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
        let mut events = Vec::new();
        for line in raw_lines {
            events.extend(parser.feed_line(line).into_iter().map(|r| format!("{r:?}")));
        }
        (events, parser.active_tool.clone(), parser.had_tool_step, parser.conversation_id.clone())
    };

    let (ev1, active1, had1, conv1) = replay(&lines);
    let (ev2, active2, had2, conv2) = replay(&lines);
    assert_eq!(ev1, ev2, "reloaded AGY history events must be identical");
    assert_eq!(active1, None, "all AGY tool steps must be closed");
    assert_eq!(active2, None);
    assert!(had1 && had2);
    assert_eq!(conv1, conv2);

    let mut p_check = AgyStreamParser::new("gemini-4-hydrogen-low", "1.5.9", None);
    let tool_calls: Vec<String> = lines
        .iter()
        .flat_map(|l| p_check.feed_line(l))
        .filter_map(|ev| match ev {
            Ok(BackendEvent::Model(ModelEvent::ToolCall { call_id, .. })) => Some(call_id.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_calls, vec!["conv-d4-restore-1:1".to_owned(), "conv-d4-restore-1:2".to_owned()]);
}
