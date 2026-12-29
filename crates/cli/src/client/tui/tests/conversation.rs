//! What the events and the live blocks do to the rows of the conversation.

use super::{event, State};
use crate::client::{live_blocks::LiveBlocks, tui::model::Row};
use serde_json::{json, Value};

/// A client that shows the session "s" after these events.
fn after<const N: usize>(events: [(&str, Value); N]) -> State {
    let mut state = State { selected: Some("s".into()), ..Default::default() };
    for (seq, (kind, data)) in (1..).zip(events) {
        state.event(&event("s", seq, kind, data));
    }
    state
}

fn rows(state: &State) -> &[Row] {
    &state.current().unwrap().rows
}

fn ids(state: &State) -> Vec<&str> {
    rows(state).iter().map(|row| row.id.as_str()).collect()
}

fn kinds(state: &State) -> Vec<&str> {
    rows(state).iter().map(|row| row.kind.as_str()).collect()
}

fn row<'a>(state: &'a State, id: &str) -> &'a Row {
    rows(state).iter().find(|row| row.id == id).unwrap()
}

#[test]
fn text_that_comes_after_a_tool_gets_a_row_of_its_own() {
    let mut state = after([("input.enqueued", json!({"message_id": "u", "text": "你好"}))]);
    let live = |text: &str| json!({"session_id": "s", "message_id": "a", "text": text, "reasoning": "这里是思考摘要"});
    state.live(&live("正在检查代码。"));
    state.event(&event("s", 2, "tool.state", json!({"call_id": "c", "name": "read", "state": "running"})));
    state.live(&live("正在检查代码。检查完成。"));
    assert_eq!(kinds(&state), ["user", "assistant", "tool", "assistant"]);
    assert_eq!((rows(&state)[1].text.as_str(), rows(&state)[3].text.as_str()), ("正在检查代码。", "检查完成。"));
}

#[test]
fn the_parts_in_the_log_give_the_same_rows_as_the_live_text() {
    let part = |step: &str, kind: &str, text: &str| {
        ("message.part", json!({"message_id": "m1", "step_id": step, "kind": kind, "text": text}))
    };
    let state = after([
        ("input.enqueued", json!({"message_id": "u1", "text": "inspect file"})),
        part("st1", "reasoning", "Thinking step 1."),
        part("st1", "text", "Opening file."),
        ("tool.state", json!({"call_id": "c1", "name": "read", "state": "succeeded"})),
        part("st2", "text", "All good."),
        (
            "message.finalized",
            json!({"message_id": "m1", "role": "assistant", "text": "Opening file.\nAll good.", "reasoning": "Thinking step 1."}),
        ),
    ]);
    assert_eq!(kinds(&state), ["user", "assistant", "tool", "assistant"]);
    let rows = rows(&state);
    assert_eq!((rows[1].text.as_str(), rows[1].reasoning.as_str()), ("Opening file.", "Thinking step 1."));
    assert_eq!(rows[3].text, "All good.");
    assert!(rows[1].finalized && rows[3].finalized);
}

#[test]
fn parts_in_the_log_change_nothing_when_the_live_text_is_ahead_of_them() {
    let mut state = after([]);
    let mut blocks = LiveBlocks::default();
    let start = json!({"session_id": "s", "message_id": "m", "rev": "1", "text": "Hello ", "reasoning": "R1 "});
    blocks.snapshot(&start);
    state.live(&start);
    let delta = json!({
        "session_id": "s", "message_id": "m", "base_rev": "1", "rev": "2",
        "text": {"append": "world"}, "reasoning": {"append": "R2"}
    });
    state.live_delta(&blocks.delta_applied(&delta).unwrap());
    for (seq, kind, text) in [(1, "text", "Hello "), (2, "text", "world"), (3, "reasoning", "R1 R2")] {
        let part = json!({"message_id": "m", "step_id": "st1", "kind": kind, "text": text});
        state.event(&event("s", seq, "message.part", part));
    }
    assert_eq!(ids(&state), ["m"]);
    assert_eq!((row(&state, "m").text.as_str(), row(&state, "m").reasoning.as_str()), ("Hello world", "R1 R2"));
}

#[test]
fn thousands_of_small_deltas_add_up_to_the_whole_text() {
    let mut state = after([]);
    let mut blocks = LiveBlocks::default();
    blocks.snapshot(&json!({"session_id": "s", "message_id": "m", "rev": "0", "text": "", "reasoning": ""}));
    for rev in 0..2000 {
        let delta = json!({
            "session_id": "s", "message_id": "m", "base_rev": rev.to_string(), "rev": (rev + 1).to_string(),
            "text": {"append": "abcd1234"}
        });
        state.live_delta(&blocks.delta_applied(&delta).unwrap());
    }
    assert_eq!(row(&state, "m").text, "abcd1234".repeat(2000));
}

/// Two turns; the second one used a tool.
fn two_turns() -> State {
    after([
        ("input.enqueued", json!({"message_id": "u1", "text": "turn 1"})),
        ("message.finalized", json!({"message_id": "a1", "role": "assistant", "text": "reply 1"})),
        ("input.enqueued", json!({"message_id": "u2", "text": "turn 2"})),
        ("tool.state", json!({"call_id": "c2", "name": "bash", "state": "succeeded"})),
        ("message.finalized", json!({"message_id": "a2", "role": "assistant", "text": "reply 2"})),
    ])
}

/// The context of the model changes to these messages of the log up to the place `through`.
fn activate(state: &mut State, seq: u64, reason: &str, through: Option<u64>, active: &[&str]) {
    let through = through.map(|seq| seq.to_string());
    let data = json!({"reason": reason, "through_seq": through, "active_message_ids": active});
    state.event(&event("s", seq, "context.activated", data));
}

const ALL: [&str; 5] = ["u1", "a1", "u2", "tool:c2", "a2"];

#[test]
fn a_revert_takes_its_rows_off_the_screen_and_the_undo_brings_them_back() {
    let mut state = two_turns();
    assert_eq!(ids(&state), ALL);
    activate(&mut state, 6, "revert", Some(2), &["u1", "a1"]);
    assert_eq!(ids(&state), ["u1", "a1"]);
    activate(&mut state, 7, "revert", Some(5), &["u1", "a1", "u2", "a2"]);
    assert_eq!(ids(&state), ALL);
}

#[test]
fn a_handoff_leaves_the_whole_conversation_on_the_screen() {
    let mut state = two_turns();
    activate(&mut state, 6, "skeletal_handoff", None, &["a2"]);
    assert_eq!(ids(&state), ALL);
    activate(&mut state, 7, "rewind_squash", Some(5), &["a2"]);
    assert_eq!(ids(&state), ALL, "a squash took away what the handoff had left");
}

#[test]
fn a_squash_keeps_what_the_user_wrote() {
    let mut state = two_turns();
    activate(&mut state, 6, "rewind_squash", Some(5), &["a2"]);
    assert_eq!(ids(&state), ["u1", "u2", "tool:c2", "a2"]);
}

#[test]
fn an_answer_of_several_steps_is_shown_once() {
    let mut state = after([("input.enqueued", json!({"message_id": "u", "text": "write it"}))]);
    let part = |step: &str, text: &str| json!({"message_id": "m", "step_id": step, "kind": "text", "text": text});
    let whole = |id: &str, text: &str, source: &str| json!({"message_id": id, "role": "assistant", "text": text, "order_source": source});
    for (seq, (kind, data)) in [
        ("message.part", part("1", "I will write it.")),
        ("tool.state", json!({"call_id": "c", "name": "write", "state": "completed"})),
        ("message.part", part("2", "It is there.\n")),
        ("message.finalized", whole("step-1", "I will write it.", "legacy_aggregated")),
        ("message.finalized", whole("m", "It is there.\n", "durable_parts")),
    ]
    .into_iter()
    .enumerate()
    {
        let mut event = event("s", 2 + seq as u64, kind, data);
        event["run_id"] = json!("r");
        state.event(&event);
    }
    let texts: Vec<&str> = rows(&state).iter().map(|row| row.text.trim_end()).collect();
    assert_eq!(texts, ["write it", "I will write it.", "write", "It is there."]);
    assert!(row(&state, "m").finalized);
    // A run without parts shows each of its messages.
    let mut old = event("s", 9, "message.finalized", whole("other", "An old answer", "legacy_aggregated"));
    old["run_id"] = json!("before");
    state.event(&old);
    assert_eq!(rows(&state).last().unwrap().text, "An old answer");
}
