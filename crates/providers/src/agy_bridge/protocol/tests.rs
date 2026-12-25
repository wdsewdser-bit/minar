use std::path::Path;

use crate::agy_bridge::transcript_file_path;
use crate::temp_dir::TempDir;

use super::*;

#[test]
fn stderr_tail_respects_utf8_boundaries() {
    // 9000 bytes; the naive cut at len - 8192 lands inside a character.
    let cjk = "中".repeat(3000);
    let tail = tail_utf8_bytes(&cjk, 8192);
    assert!(tail.len() <= 8192 && tail.ends_with('中'));
    let lossy = String::from_utf8_lossy(&[0xFF; 9000]).into_owned();
    let tail = tail_utf8_bytes(&lossy, 8192);
    assert!(tail.len() <= 8192 && tail.chars().all(|c| c == '\u{FFFD}'));
    assert_eq!(tail_utf8_bytes("short", 8192), "short");
}

/// A parser that has seen the start of `conversation`, whose transcript is below `brain`.
fn parser(brain: &Path, conversation: &str) -> AgyStreamParser {
    let mut parser = AgyStreamParser::new("gemini-4-hydrogen-high", "1.5.9", Some(brain.to_path_buf()));
    parser.feed_line(&json!({"event": "init", "conversation_id": conversation}).to_string());
    parser
}

fn write_transcript(brain: &Path, conversation: &str, lines: &str) {
    let file = transcript_file_path(brain, conversation);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, lines).unwrap();
}

/// The reasoning that one look at the transcript finds.
async fn new_thoughts(parser: &mut AgyStreamParser) -> Vec<String> {
    let events = parser.poll_thinking_async().await;
    let text = |event| match event {
        Ok(BackendEvent::Model(ModelEvent::ReasoningDelta { text })) => text,
        other => panic!("not reasoning: {other:?}"),
    };
    events.into_iter().map(text).collect()
}

#[tokio::test]
async fn reasoning_is_read_from_the_transcript_while_the_turn_runs_and_only_once() {
    let brain = TempDir::new();
    let mut parser = parser(&brain, "conv-x");
    assert!(new_thoughts(&mut parser).await.is_empty(), "there is no transcript yet");

    write_transcript(
        &brain,
        "conv-x",
        concat!(
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","thinking":"step1 thought"}"#,
            "\n",
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","content":"plain"}"#,
            "\n",
            r#"{"step_index":3,"type":"PLANNER_RESPONSE","reasoning":"step3 thought"}"#,
            "\n"
        ),
    );
    assert_eq!(new_thoughts(&mut parser).await, ["step1 thought", "step3 thought"]);
    assert!(!parser.saw_result);
    assert!(new_thoughts(&mut parser).await.is_empty(), "nothing is repeated");
}

#[tokio::test]
async fn a_recorded_transcript_gives_the_reasoning_of_its_steps_in_order() {
    let brain = TempDir::new();
    let recorded =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../bridge/agy/fixtures/sanitized/resident-interactive-turn.jsonl");
    write_transcript(&brain, "conv-fixture-01", &std::fs::read_to_string(recorded).unwrap());
    let thoughts = new_thoughts(&mut parser(&brain, "conv-fixture-01")).await;
    assert_eq!(thoughts, ["First inspect src/lib.rs via run_code.", "Tool returned 42, now answer."]);
}
