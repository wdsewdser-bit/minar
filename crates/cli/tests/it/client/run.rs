//! The command run: what it prints, and the exit code that a script gets.

use harness_types::events::LiveBlock;
use serde_json::{json, Value};

use crate::support::{Client, TestServer};

/// What the server says about the end of the run.
fn finished(events: &[Value]) -> &Value {
    let end = events.iter().find(|event| event["params"]["type"] == "run.finished");
    &end.expect("the end of the run")["params"]["data"]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_answer_is_printed_and_all_of_it() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let long = "0123456789".repeat(4_500);
    for answer in ["short", &long] {
        server.model.push_text(&[&answer[..2], &answer[2..]]);
        let ran = client.run(&["run", "Say something"], "").await;
        assert_eq!(ran.code, Some(0), "{}", ran.notices);
        assert_eq!(ran.output.strip_suffix('\n'), Some(answer));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_has_the_events_and_the_answer_as_it_grows() {
    let server = TestServer::start(None).await;
    let go_on = server.model.push_held("first ", "second");
    let client = Client::new(server.port);
    let mut run = client.start(&["run", "Say something", "--json"]);
    run.prints("stream.snapshot").await;
    go_on.send(()).unwrap();
    let ran = run.end().await;
    assert_eq!(ran.code, Some(0), "{}", ran.notices);

    let events = ran.json();
    let mut live = None::<LiveBlock>;
    let mut deltas = 0;
    for event in &events {
        let params = event["params"].clone();
        match event["method"].as_str() {
            Some("stream.snapshot") => live = Some(serde_json::from_value(params).unwrap()),
            Some("stream.delta") => {
                let block = live.as_mut().expect("the answer so far comes first");
                assert!(block.apply_delta(serde_json::from_value(params).unwrap()), "{event}");
                deltas += 1;
            }
            _ => {}
        }
    }
    assert!(deltas > 0, "the whole answer came again");
    assert_eq!(live.unwrap().text, "first second");
    assert_eq!(finished(&events)["status"], "succeeded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_stream_leaves_out_nothing_but_the_growing_answer() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let session = server.chat("quiet", "vanilla_classic").await.session_id;
    server.model.push_call("write", json!({"path": "asked.txt", "content": "written"}));
    server.model.push_text(&["written ", "now"]);
    let run = ["run", "Write it", "--session", &session, "--json", "--no-stream"];
    let ran = client.run(&run, "/approve once\n").await;
    assert_eq!(ran.code, Some(0), "{}", ran.notices);
    let events = ran.json();
    assert!(events.iter().all(|event| event["method"] == "event"), "{}", ran.output);
    for kind in ["run.started", "tool.state", "message.finalized", "run.finished"] {
        assert!(events.iter().any(|event| event["params"]["type"] == kind), "no {kind}: {}", ran.output);
    }
    assert!(finished(&events)["usage"].is_object(), "{}", ran.output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_fails_ends_with_code_1() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    server.model.push_refusal();
    let ran = client.run(&["run", "Fail"], "").await;
    assert_eq!(ran.code, Some(1));
    assert!(ran.notices.contains("Run failed: "), "{}", ran.notices);
    server.model.push_refusal();
    let ran = client.run(&["run", "Fail", "--json"], "").await;
    assert_eq!(ran.code, Some(1));
    assert_eq!(finished(&ran.json())["status"], "failed");
    let ran = client.run(&["run", "Hello", "--session", "missing"], "").await;
    assert_eq!(ran.code, Some(1), "{}", ran.notices);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_permission_ends_with_code_3() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    // A script without an input must not wait for ever.
    let answers = [("once", 0), ("always", 0), ("reject", 3), ("", 3)];
    for (answer, code) in answers {
        let chat = server.chat(&format!("answer-{answer}"), "vanilla_classic").await;
        let run = ["run", "Write it", "--session", &chat.session_id];
        server.model.push_call("write", json!({"path": "asked.txt", "content": "written"}));
        let input = if answer.is_empty() { String::new() } else { format!("/approve {answer}\n") };
        let ran = client.run(&run, &input).await;
        assert_eq!(ran.code, Some(code), "{answer}: {}", ran.notices);
        assert!(ran.notices.contains("[approval: "), "{answer}: {}", ran.notices);
        assert_eq!(server.workspace(&chat).join("asked.txt").exists(), code == 0, "{answer}");
        if answer == "always" {
            server.model.push_call("write", json!({"path": "again.txt", "content": "written"}));
            let again = client.run(&run, "").await;
            assert_eq!(again.code, Some(0), "{}", again.notices);
            assert!(!again.notices.contains("[approval: "), "{}", again.notices);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_in_the_background_keeps_the_run_until_its_result_is_answered() {
    let server = TestServer::start(None).await;
    let client = Client::new(server.port);
    let chat = server.chat("background", "vanilla_classic").await;
    let (cmd, shell) = if cfg!(windows) { ("ping -n 3 127.0.0.1", "cmd") } else { ("sleep 2", "bash") };
    let training = json!({"cmd": cmd, "shell": shell, "background": true, "rationale": "Train it"});
    server.model.push_call("bash", training);
    server.model.push_text(&["The training runs."]);
    server.model.push_text(&["The training is done."]);
    let ran = client.run(&["run", "Train it", "--session", &chat.session_id], "/approve once\n").await;
    assert_eq!(ran.code, Some(0), "{}", ran.notices);
    assert_eq!(ran.output.trim(), "The training is done.", "{}", ran.notices);
    assert!(ran.notices.contains("Waiting for work in the background"), "{}", ran.notices);
}
