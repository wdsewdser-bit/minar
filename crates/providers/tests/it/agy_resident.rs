//! AGY's resident process: one `agy` for all turns of a session.
//!
//! The clock is paused: it only moves on when nothing is running, so the short limits below cannot expire because the
//! machine is busy.

#[cfg(windows)]
mod live;
mod scripted_agy;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use harness_providers::agy_bridge::{
    format_interrupted_resume_prefix, transcript_file_path, AgyBridge, AgyMcpSessionEnv,
};
use harness_types::{BackendEvent, ProviderError};
use serde_json::{json, Value};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::support::temp_dir::TempDir;
use crate::support::turn_events::{assert_cancelled, assert_finished, collect, text, thinking, usage, TurnEvent};
use scripted_agy::{append_to_transcript, failure, init, reply, step, success, thought, Answer, Setup};

const MODEL: &str = "gemini-4-hydrogen-low";

const CARBON: &str = "gemini-4-carbon-low";

/// How long a prompt may stay unconfirmed, and how long a confirmed turn may be silent.
const CONFIRM_LIMIT: Duration = Duration::from_millis(150);

const PATIENCE: Duration = Duration::from_millis(400);

/// The failure of a turn that must not be sent again.
#[track_caller]
fn not_replayed(events: &[TurnEvent]) -> &str {
    match events.last() {
        Some(Err(ProviderError::Transport { message, retryable: false }))
            if message.contains("AGY_RESIDENT_NOT_REPLAYED") =>
        {
            message
        }
        _ => panic!("not such a failure: {events:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn all_turns_of_a_session_use_one_process_and_show_only_their_own_thinking() {
    let t = Setup::new();
    for prompt in ["one", "two", "three"] {
        let events = t.run("s", prompt).await;
        assert_finished(&events);
        assert_eq!(text(&events), format!("reply:{prompt}"));
        assert_eq!(thinking(&events), [format!("thought:{prompt}")]);
    }
    t.bridge.close_session("s");
    assert_eq!(t.agy.history(), ["start 100", "100: one", "100: two", "100: three", "end 100"]);
}

#[tokio::test(start_paused = true)]
async fn each_session_has_its_own_process_and_conversation() {
    let t = Setup::new();
    let sessions = ["a", "b", "c", "d", "e"];
    let mut turns = Vec::new();
    for session in sessions {
        turns.push(t.start(session, "the same").await);
    }
    for turn in turns {
        assert_finished(&collect(turn).await);
    }
    let conversations: HashSet<_> = sessions.map(|session| t.bridge.session_conversation_id(session).unwrap()).into();
    assert_eq!(conversations.len(), 5);
    let count = |what: &str| t.agy.history().iter().filter(|entry| entry.starts_with(what)).count();
    assert_eq!((count("start"), count("end")), (5, 0));
    t.bridge.shutdown(Duration::from_secs(2)).await;
    assert_eq!((count("start"), count("end")), (5, 5));
}

#[tokio::test(start_paused = true)]
async fn a_turn_in_another_folder_gets_a_new_process_for_the_same_conversation() {
    let t = Setup::new();
    assert_finished(&t.run("s", "first").await);
    let folder = TempDir::new();
    assert_finished(&collect(t.start_with("s", "second", MODEL, &folder, None).await).await);
    // Two processes would write the same conversation, so the old one ends first.
    assert_eq!(t.agy.history(), ["start 100", "100: first", "end 100", "start 101", "101: second"]);
    assert!(t.agy.was_started_with(1, "--conversation", "conv-100"));
}

#[tokio::test(start_paused = true)]
async fn another_model_starts_ahead_of_the_next_turn_which_waits_for_it() {
    let t = Setup::new();
    t.bridge.prewarm_resident_model("s", CARBON);
    assert_finished(&t.run("s", "first").await);
    t.bridge.prewarm_resident_model("s", MODEL);
    assert_finished(&t.run("s", "same model").await);
    assert_eq!(t.agy.history(), ["start 100", "100: first", "100: same model"]);

    let start = t.agy.hold_next_start();
    t.bridge.prewarm_resident_model("s", "gemini-only-passed-by");
    t.bridge.prewarm_resident_model("s", CARBON);
    t.agy.until("start 101").await;
    let turn = t.start_with("s", "second", CARBON, &t.dir, None).await;
    drop(start);
    assert_finished(&collect(turn).await);
    assert_eq!(t.agy.history()[3..], ["end 100", "start 101", "101: second"]);
    assert!(t.agy.was_started_with(1, "--conversation", "conv-100"));
    assert!(t.agy.was_started_with(1, "--model", CARBON));
}

#[tokio::test(start_paused = true)]
async fn another_model_does_not_disturb_the_running_turn() {
    let t = Setup::with(Answer::Confirmation);
    let turn = t.start("s", "first").await;
    t.agy.until("100: first").await;
    t.bridge.prewarm_resident_model("s", CARBON);
    t.agy.says(0, success("conv-100", "done"));
    assert_finished(&collect(turn).await);
    assert_eq!(t.agy.history(), ["start 100", "100: first"]);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_turn_ends_its_process_and_the_next_one_starts_at_once() {
    let t = Setup::with(Answer::Confirmation);
    let turn = t.start("s", "old").await;
    t.agy.until("100: old").await;
    assert!(!t.bridge.cancel_resident_run_now("s", "stale"));
    t.agy.answers(Answer::Whole);
    assert!(t.bridge.cancel_resident_run_now("s", "old"));
    assert_cancelled(&collect(turn).await);
    t.agy.until("start 101").await;
    t.agy.says(0, success("conv-100", "stale output"));
    let events = t.run("s", "next").await;
    assert_finished(&events);
    let next = format_interrupted_resume_prefix(None, "next");
    assert_eq!(text(&events), format!("reply:{next}"));
    assert_eq!(t.agy.history(), ["start 100", "100: old", "end 100", "start 101", &format!("101: {next}")]);
    assert_eq!(t.conversation().as_deref(), Some("conv-100"));
}

#[tokio::test(start_paused = true)]
async fn a_stopped_turn_stops_its_tools_and_the_next_prompt_names_the_last_one() {
    let t = Setup::with(Answer::Confirmation);
    let tools = CancellationToken::new();
    let mcp = AgyMcpSessionEnv { tool_cancel: Some(tools.clone()), ..Default::default() };
    let turn = t.start_with("s", "old", MODEL, &t.dir, Some(mcp.clone())).await;
    t.agy.until("100: old").await;
    t.agy.says(
        0,
        step("conv-100", json!({"step_type": "tool", "step_index": 1, "state": "ACTIVE", "tool_name": "bash"})),
    );
    // The turn has read the line once it has nothing left to do.
    sleep(Duration::from_millis(20)).await;
    assert!(!tools.is_cancelled());
    t.agy.answers(Answer::Whole);
    assert!(t.bridge.signal_run_cancel("s", "old"));
    let events = collect(turn).await;
    assert_cancelled(&events);
    let interrupted =
        |event: &TurnEvent| matches!(event, Ok(BackendEvent::StateChanged { state }) if state == "interrupted");
    assert!(events.iter().any(interrupted), "{events:?}");
    assert!(tools.is_cancelled());
    assert_finished(&collect(t.start_with("s", "next", MODEL, &t.dir, Some(mcp)).await).await);
    let next = format_interrupted_resume_prefix(Some("bash"), "next");
    assert_eq!(t.agy.history(), ["start 100", "100: old", "end 100", "start 101", &format!("101: {next}")]);
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_is_stopped_before_its_prompt_was_sent_sends_nothing() {
    type Stop = fn(&AgyBridge) -> bool;
    let stops: [Stop; 2] = [|b| b.cancel_resident_run_now("s", "second"), |b| b.signal_run_cancel("s", "second")];
    for stop in stops {
        let t = Setup::new();
        assert_finished(&t.run("s", "first").await);
        // The task of the turn has not run yet: this test has not waited for anything since it was started.
        let turn = t.start("s", "second").await;
        assert!(stop(&t.bridge));
        assert_cancelled(&collect(turn).await);
        assert_finished(&t.run("s", "third").await);
        // The model does not know the second prompt, so the third one says nothing about it.
        assert_eq!(t.agy.history(), ["start 100", "100: first", "end 100", "start 101", "101: third"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_turn_cancelled_while_its_process_starts_leaves_no_process_behind() {
    let t = Setup::new();
    assert_finished(&t.run("s", "first").await);
    let start = t.agy.hold_next_start();
    t.bridge.prewarm_resident_model("s", CARBON);
    let turn = t.start_with("s", "unsent", CARBON, &t.dir, None).await;
    assert!(t.bridge.cancel_resident_run_now("s", "unsent"));
    assert_cancelled(&collect(turn).await);
    t.agy.until("start 101").await;
    drop(start);
    t.agy.until("end 101").await;
    assert_eq!(t.agy.history(), ["start 100", "100: first", "end 100", "start 101", "end 101"]);
}

#[tokio::test(start_paused = true)]
async fn a_turn_ends_when_its_session_loses_the_process() {
    let t = Setup::with(Answer::Confirmation);
    let turn = t.start("s", "prompt").await;
    t.agy.until("100: prompt").await;
    assert!(t.bridge.close_resident_session("s"));
    assert_cancelled(&collect(turn).await);
    assert_eq!(t.agy.history(), ["start 100", "100: prompt", "end 100"]);

    let t = Setup::new();
    t.agy.first_line(Value::Null);
    let turn = t.start("s", "unsent").await;
    t.agy.until("start 100").await;
    assert!(t.bridge.close_resident_session("s"));
    assert_cancelled(&collect(turn).await);
    // Without waiting for the end of the time that a start may take.
    t.agy.until("end 100").await;
    assert_eq!(t.agy.history(), ["start 100", "end 100"]);
}

#[tokio::test(start_paused = true)]
async fn switched_off_the_process_ends_with_its_turn_and_none_follows() {
    let t = Setup::with(Answer::Confirmation);
    let turn = t.start("s", "finishes").await;
    t.agy.until("100: finishes").await;
    t.bridge.set_resident_enabled("s", false);
    assert_eq!(t.agy.history(), ["start 100", "100: finishes"]);
    t.agy.says(0, success("conv-100", "done"));
    assert_finished(&collect(turn).await);
    assert!(!t.bridge.has_resident_process("s"));

    t.bridge.set_resident_enabled("s", true);
    let turn = t.start("s", "is cancelled").await;
    t.agy.until("101: is cancelled").await;
    t.bridge.set_resident_enabled("s", false);
    assert!(t.bridge.cancel_resident_run_now("s", "is cancelled"));
    assert_cancelled(&collect(turn).await);
    assert!(!t.bridge.has_resident_process("s"));

    // Without a turn it ends at once.
    t.bridge.set_resident_enabled("s", true);
    t.agy.answers(Answer::Whole);
    assert_finished(&t.run("s", "last").await);
    assert!(t.bridge.has_resident_process("s"));
    t.bridge.set_resident_enabled("s", false);
    assert!(!t.bridge.has_resident_process("s"));
    let last = format!("102: {}", format_interrupted_resume_prefix(None, "last"));
    let all = [
        "start 100",
        "100: finishes",
        "end 100",
        "start 101",
        "101: is cancelled",
        "end 101",
        "start 102",
        &last,
        "end 102",
    ];
    assert_eq!(t.agy.history(), all);
}

#[tokio::test(start_paused = true)]
async fn only_a_turn_whose_prompt_was_not_sent_runs_as_a_print_call() {
    let falls_back = |events: &[TurnEvent]| {
        events.iter().any(
            |event| matches!(event, Ok(BackendEvent::Warning { message }) if message.contains("AGY_RESIDENT_FALLBACK")),
        )
    };
    let t = Setup::new();
    t.agy.refuses_to_start.store(true, Ordering::SeqCst);
    let events = t.run("s", "message").await;
    assert!(falls_back(&events), "{events:?}");
    assert_eq!(t.agy.history(), ["start 100", "print: message"]);
    assert!(!t.bridge.has_resident_process("s"));

    let t = Setup::new();
    assert_finished(&t.run("s", "first").await);
    t.agy.exits(0);
    let events = t.run("s", "second").await;
    assert!(falls_back(&events), "{events:?}");
    assert_eq!(t.agy.history(), ["start 100", "100: first", "end 100", "print: second"]);

    for answer in [Answer::ConfirmationThenExit, Answer::Nothing, Answer::ConfirmationOfAnotherConversation] {
        let t = Setup::with(answer);
        let tools = CancellationToken::new();
        let mcp = AgyMcpSessionEnv { tool_cancel: Some(tools.clone()), ..Default::default() };
        let events = collect(t.start_with("s", "message", MODEL, &t.dir, Some(mcp)).await).await;
        not_replayed(&events);
        assert!(!falls_back(&events), "{events:?}");
        assert_eq!(t.agy.history(), ["start 100", "100: message", "end 100"], "{answer:?}");
        assert_eq!(t.conversation().as_deref(), Some("conv-100"));
        assert!(!t.bridge.has_resident_process("s"));
        assert_eq!(tools.is_cancelled(), answer == Answer::ConfirmationThenExit, "{answer:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_process_that_does_not_name_its_conversation_gets_no_prompt() {
    let not_a_name = |name: &str| json!({"event": "init", "conversation_id": name});
    let first_lines = [
        json!({"event": "result", "result": {"conversation_id": "unconfirmed"}}),
        json!({"event": "init"}),
        not_a_name(""),
        not_a_name("../elsewhere"),
        Value::Null,
    ];
    for first_line in first_lines {
        let t = Setup::new();
        t.agy.first_line(first_line.clone());
        let events = t.run("s", "message").await;
        assert_eq!(t.agy.history(), ["start 100", "end 100", "print: message"], "{first_line}");
        let captured = |event: &TurnEvent| matches!(event, Ok(BackendEvent::CheckpointCaptured { .. }));
        assert!(!events.iter().any(captured), "{first_line}: {events:?}");
        assert_eq!(t.conversation(), None);
    }
}

#[tokio::test(start_paused = true)]
async fn a_process_that_resumes_another_conversation_gets_no_prompt() {
    let t = Setup::new();
    assert!(t.bridge.restore_conversation("s", "conv-old"));
    t.agy.first_line(init("conv-other"));
    t.run("s", "message").await;
    assert_eq!(t.agy.history(), ["start 100", "end 100", "print: message"]);
    assert_eq!(t.conversation().as_deref(), Some("conv-old"));
}

#[tokio::test(start_paused = true)]
async fn the_conversation_of_another_session_is_refused() {
    let t = Setup::new();
    t.agy.first_line(init("conv-100"));
    assert_finished(&t.run("owner", "first").await);
    not_replayed(&t.run("s", "second").await);
    assert_eq!(t.agy.history(), ["start 100", "100: first", "start 101", "end 101"]);
    assert_eq!(t.conversation(), None);
    assert!(t.bridge.has_resident_process("owner"));
}

#[tokio::test(start_paused = true)]
async fn a_prompt_has_to_be_confirmed_in_time_whatever_else_happens() {
    let t = Setup::with(Answer::Nothing);
    let mut turn = Box::pin(t.run("s", "message"));
    assert!(tokio::time::timeout(CONFIRM_LIMIT / 2, &mut turn).await.is_err());
    append_to_transcript(&t.agy.brain, "conv-100", &json!({"type": "PLANNER_RESPONSE"}));
    let start = tokio::time::Instant::now();
    assert!(not_replayed(&turn.await).contains("did not acknowledge"));
    assert!(start.elapsed() < CONFIRM_LIMIT, "the clock is paused, so this is exact: {:?}", start.elapsed());

    let t = Setup::with(Answer::Nothing);
    let turn = t.start("s", "message").await;
    t.agy.until("100: message").await;
    t.agy.says(0, success("conv-100", "an answer to what?"));
    assert!(not_replayed(&collect(turn).await).contains("before acknowledging"));
}

#[tokio::test(start_paused = true)]
async fn what_comes_before_the_confirmation_is_not_about_this_turn() {
    let t = Setup::with(Answer::Nothing);
    let turn = t.start("s", "message").await;
    t.agy.until("100: message").await;
    for line in [
        reply("conv-100", "late words of the last turn"),
        step("conv-100", json!({"step_type": "user_input", "step_index": 1, "state": "DONE"})),
        reply("conv-100", "answer"),
        success("conv-100", "answer"),
    ] {
        t.agy.says(0, line);
    }
    let events = collect(turn).await;
    assert_finished(&events);
    assert_eq!(text(&events), "answer");
}

#[tokio::test(start_paused = true)]
async fn a_confirmed_turn_lasts_as_long_as_something_happens() {
    let steps: [fn(&Setup, usize); 2] = [
        |t, _| t.agy.says(0, reply("conv-100", "x")),
        |t, index| append_to_transcript(&t.agy.brain, "conv-100", &thought(index, "still thinking")),
    ];
    for step in steps {
        let t = Setup::with(Answer::Confirmation);
        let turn = t.start("s", "slow").await;
        t.agy.until("100: slow").await;
        for index in 1..5 {
            sleep(PATIENCE / 2 + Duration::from_millis(100)).await;
            step(&t, index);
        }
        t.agy.says(0, success("conv-100", "done"));
        assert_finished(&collect(turn).await);
        assert!(t.bridge.has_resident_process("s"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_running_host_tool_is_not_silence_but_what_follows_is() {
    let t = Setup::with(Answer::Confirmation);
    let tools = CancellationToken::new();
    let mcp = AgyMcpSessionEnv { tool_cancel: Some(tools.clone()), ..Default::default() };
    let tool = mcp.tool_activity.start();
    let turn = t.start_with("s", "prompt", MODEL, &t.dir, Some(mcp)).await;
    let mut events = Box::pin(collect(turn));
    assert!(tokio::time::timeout(PATIENCE * 5, &mut events).await.is_err(), "the tool still runs");
    assert!(!tools.is_cancelled());
    drop(tool);
    assert!(not_replayed(&events.await).contains("idle after acknowledgment"));
    assert!(tools.is_cancelled());
    // Sent once more, the prompt would repeat what it did.
    assert_eq!(t.agy.history(), ["start 100", "100: prompt", "end 100"]);
}

#[tokio::test(start_paused = true)]
async fn text_alone_does_not_end_a_turn() {
    let t = Setup::with(Answer::Confirmation);
    let turn = t.start("s", "prompt").await;
    t.agy.until("100: prompt").await;
    t.agy.says(0, step("conv-100", json!({"step_type": "agent_response", "state": "DONE", "text_delta": "body"})));
    let mut events = Box::pin(collect(turn));
    assert!(tokio::time::timeout(PATIENCE / 2, &mut events).await.is_err());
    t.agy.says(0, success("conv-100", "body"));
    let events = events.await;
    assert_finished(&events);
    assert_eq!(text(&events), "body");
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_turn_says_whether_a_tool_has_run() {
    for has_run in [false, true] {
        let t = Setup::with(Answer::Confirmation);
        let mcp = AgyMcpSessionEnv::default();
        let host = mcp.tool_activity.clone();
        let turn = t.start_with("s", "old", MODEL, &t.dir, Some(mcp)).await;
        t.agy.until("100: old").await;
        if has_run {
            drop(host.start());
        }
        t.agy.says(0, failure("conv-100", "RESOURCE_EXHAUSTED: quota"));
        let events = collect(turn).await;
        let Some(Err(ProviderError::RateLimited { message, .. })) = events.last() else {
            panic!("not a rate limit: {events:?}");
        };
        assert_eq!(message.contains("the task is not sent again by itself"), has_run, "{message}");
        assert!(!t.bridge.has_resident_process("s"));
        t.agy.answers(Answer::Whole);
        assert_finished(&t.run("s", "next").await);
        let next = if has_run { format_interrupted_resume_prefix(None, "next") } else { "next".to_owned() };
        assert_eq!(t.agy.history(), ["start 100", "100: old", "end 100", "start 101", &format!("101: {next}")]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_turn_tells_its_usage_once_the_prompt_was_confirmed() {
    for (answer, counted) in [(Answer::Confirmation, vec![90]), (Answer::Nothing, vec![])] {
        for error in ["went wrong", "RESOURCE_EXHAUSTED: quota"] {
            let t = Setup::with(answer);
            let turn = t.start("s", "prompt").await;
            t.agy.until("100: prompt").await;
            let mut result = failure("conv-100", error);
            result["result"]["usage"] = json!({"input_tokens": 90});
            t.agy.says(0, result);
            let events = collect(turn).await;
            assert!(matches!(events.last(), Some(Err(_))), "{events:?}");
            let input: Vec<_> = usage(&events).iter().map(|usage| usage.input_tokens).collect();
            assert_eq!(input, counted, "{answer:?}, {error}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn old_thinking_is_not_shown_when_the_transcript_is_missing_or_another_file() {
    for replaced in [false, true] {
        let t = Setup::new();
        assert_finished(&t.run("s", "old").await);
        let path = transcript_file_path(&t.agy.brain, "conv-100");
        if replaced {
            replace(&path, &[json!({"type": "PLANNER_RESPONSE", "thinking": "stale"})]);
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        let events = t.run("s", "fresh").await;
        assert_finished(&events);
        // Without the old steps nobody knows which ones are new when the file turns up again.
        assert_eq!(thinking(&events), if replaced { vec!["thought:fresh"] } else { vec![] });
    }
}

#[tokio::test(start_paused = true)]
async fn a_transcript_replaced_during_the_turn_costs_only_its_thinking() {
    let t = Setup::with(Answer::Confirmation);
    let turn = t.start("s", "same").await;
    t.agy.until("100: same").await;
    // Time for a look at the first file.
    sleep(Duration::from_millis(110)).await;
    let steps = [json!({"type": "USER_INPUT", "content": "same"}), thought(1, "stale")];
    replace(&transcript_file_path(&t.agy.brain, "conv-100"), &steps);
    t.agy.says(0, success("conv-100", "fresh body"));
    let events = collect(turn).await;
    assert_finished(&events);
    assert_eq!(text(&events), "fresh body");
    assert!(thinking(&events).is_empty());
}

/// Puts another file in the place of this one.
fn replace(path: &Path, steps: &[Value]) {
    let other = path.with_extension("other");
    std::fs::write(&other, steps.iter().map(|step| format!("{step}\n")).collect::<String>()).unwrap();
    std::fs::rename(other, path).unwrap();
}
