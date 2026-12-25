//! Notes that a model leaves in its answer, and files that the server reads for it before the turn.

use serde_json::json;

use super::{chat_with, ends_with_note};
use crate::support::TestServer;

const ANSWER: &str = concat!(
    "Final answer ",
    "<note kind=\"decision\" task_key=\"k1\" status=\"active\" evidence_seq=\"1\">Use real notes</note>",
    "<note kind=\"decision\" task_key=\"bad\" status=\"active\" evidence_seq=\"99999\">Invalid seq</note>",
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_notes_of_an_answer_are_kept_and_taken_out_of_its_text() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("notes", "ultra_saver").await;
    server.model.push_text(&[ANSWER]);
    let turn = chat.turn("Leave two notes").await;
    let answer = &turn.answer()["data"];
    assert_eq!(answer["text"], "Final answer");
    assert_eq!(answer["note_diagnostics"].as_array().unwrap().len(), 1, "{answer}");
    let notes = turn.all("note.recorded");
    assert_eq!(notes.len(), 2);
    let note = |content: &str| &notes.iter().find(|note| note["data"]["content"] == content).unwrap()["data"];
    let (real, invented) = (note("Use real notes"), note("Invalid seq"));
    assert_eq!((&real["evidence_seq"], &real["status"]), (&json!(1), &json!("active")));
    assert_eq!((&invented["evidence_seq"], &invented["status"]), (&json!(null), &json!("active")));
    assert_eq!(invented["evidence_status"], "unverified_evidence");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notes_stay_in_the_text_when_the_feature_is_off() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("notes-{on}"), json!({"enable_inline_notes": on})).await;
        server.model.push_text(&[ANSWER]);
        let turn = chat.turn("Leave two notes").await;
        assert_eq!(turn.all("note.recorded").len(), if on { 2 } else { 0 });
        assert_eq!(turn.answer()["data"]["text"].as_str().unwrap().contains("<note"), !on);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_named_place_in_a_file_is_read_before_the_turn_when_prefetch_is_on() {
    let server = TestServer::start(None).await;
    for (preset, on) in [("vanilla_classic", false), ("vanilla_classic", true), ("ultra_saver", true)] {
        let mut chat = server.chat(&format!("{preset}-{on}"), preset).await;
        chat.set_features(json!({"enable_prefetch": on})).await;
        std::fs::write(server.workspace(&chat).join("slice.txt"), "PREFETCH_SOURCE_SENTINEL\nline 2\n").unwrap();
        server.model.take_requests();
        let turn = chat.turn("read slice.txt:1-2").await;
        let action = &turn.all("prefetch.completed")[0]["data"]["action"];
        assert_eq!(action, if on { "prefetch" } else { "skipped" }, "{preset}");
        let requests = server.model.take_requests();
        assert!(!requests.iter().any(|request| request.run_id.as_str() == "prefetch"), "no model is needed for this");
        let request = requests.last().unwrap();
        assert!(!request.system_layers.join("\n").contains("PREFETCH_SOURCE_SENTINEL"), "the cached part changed");
        assert_eq!(ends_with_note(request, "PREFETCH_SOURCE_SENTINEL"), on, "{preset}");
    }
}
