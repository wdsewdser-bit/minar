//! Every feature on and off: what it changes for the model, for the events and for the files.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use harness_providers::{claude_bridge::resolve_claude_transcript_path, ClaudeBridge, ClaudeBridgeConfig};
use harness_types::features::HarnessFeatures;
use serde_json::{json, Value};

use super::{chat_with, request_of, tool_outputs};
use crate::support::{command, Chat, TestServer};

/// Where the behaviour of each feature is tested, here with both values.
const TESTED: [(&str, &str); 24] = [
    ("agy_resident", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("anti_slump_mode", "anti_slump.rs"),
    ("enable_anti_slump", "anti_slump.rs"),
    ("enable_bash_compress", "a_long_output_of_a_command_is_folded_only_when_that_is_on"),
    ("enable_browser", "fixed when a session is made: tests of the browser policy in harness-server"),
    ("enable_chat_image_preview", "the_image_preview_of_the_page_does_not_change_the_tools"),
    ("enable_in_turn_handoff", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("enable_inline_notes", "notes.rs"),
    ("enable_prefetch", "notes.rs"),
    ("enable_rationale", "tools.rs"),
    ("enable_rewind_squash", "a_squash_puts_a_summary_in_place_of_the_turns_only_when_that_is_on"),
    ("enable_silent_preflight", "a_broken_file_is_reported_only_when_the_check_is_on"),
    ("enable_skeletal_handoff", "the_ledger_is_part_of_the_system_text_only_with_the_skeletal_handoff"),
    ("enable_subagents", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("enable_thinking_tail_strip", "the_thinking_of_the_last_turn_is_cut_off_only_when_that_is_on"),
    ("enable_tier2_preflight", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("enable_turn_quota", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("enable_web_search", "a_program_reaches_the_web_only_when_that_is_on"),
    ("handoff_force_percent", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("handoff_soft_remind_percent", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("image_ttl_turns", "settings_that_a_component_behind_the_server_reads_are_kept"),
    ("soft_gate", "a_large_read_comes_with_a_hint_only_when_that_is_on"),
    ("text_picture_models", "only_the_chosen_models_get_pictures in harness-types"),
    ("tool_surface_mode", "the_tool_surface_offers_exactly_these_tools"),
];

#[test]
fn every_feature_has_a_test_of_its_behaviour() {
    let features = serde_json::to_value(HarnessFeatures::vanilla_classic()).unwrap();
    let known: BTreeSet<&str> = features.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(known, TESTED.iter().map(|(name, _)| *name).collect(), "a new feature needs a test and a line above");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tool_surface_offers_exactly_these_tools() {
    let server = TestServer::start(None).await;
    let classic =
        "ask_parent bash browser edit effort glob grep job read report report_blocker report_safety_block run_code subagent write";
    let compact = "ask_parent effort job report report_blocker report_safety_block run_code subagent";
    for (mode, expected) in [("classic_tools", classic), ("compact_2", compact)] {
        let mut chat = chat_with(&server, mode, json!({"tool_surface_mode": mode})).await;
        let request = request_of(&server, &mut chat, "tools").await;
        let tools = request.tools_schema["tools"].as_array().unwrap();
        let names: BTreeSet<_> = tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(names, expected.split(' ').collect(), "{mode}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_image_preview_of_the_page_does_not_change_the_tools() {
    let server = TestServer::start(None).await;
    let mut offered = Vec::new();
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("preview-{on}"), json!({"enable_chat_image_preview": on})).await;
        assert_eq!(chat.features().await["enable_chat_image_preview"], on);
        offered.push(request_of(&server, &mut chat, "tools").await.tools_schema);
    }
    assert!(!offered[0]["tools"].as_array().unwrap().is_empty());
    assert_eq!(offered[0], offered[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ledger_is_part_of_the_system_text_only_with_the_skeletal_handoff() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("ledger-{on}"), json!({"enable_skeletal_handoff": on})).await;
        let request = request_of(&server, &mut chat, "system text").await;
        assert_eq!(request.system_layers.join("\n").contains("[L3.1 核心账本与 Pin 永驻]"), on);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_file_is_reported_only_when_the_check_is_on() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let features = json!({"tool_surface_mode": "compact_2", "enable_silent_preflight": on});
        let mut chat = chat_with(&server, &format!("check-{on}"), features).await;
        let write = "return await h.write('broken.json', '{', {force:true});";
        server.model.push_call("run_code", json!({"code": write}));
        let turn = chat.turn("write a broken file").await;
        assert_eq!(!turn.all("preflight.checked").is_empty(), on);
        let output = tool_outputs(&server.model.take_requests().pop().unwrap());
        let report = |name: &str| {
            let text = output.lines().find_map(|line| line.strip_prefix(&format!("[run_code] {name}: ")))?;
            Some(serde_json::from_str::<Value>(text).unwrap())
        };
        if on {
            assert_eq!(report("preflight").expect("the check")["status"], "failed", "{output}");
            let found = report("diagnostics").expect("what the check found");
            assert_eq!(found[0]["path"], "broken.json", "{output}");
            assert!(found[0]["message"].as_str().unwrap().contains("invalid JSON"), "{output}");
        } else {
            assert_eq!((report("preflight"), report("diagnostics")), (None, None), "{output}");
            assert!(!output.contains("invalid JSON"), "{output}");
        }
        let written = std::fs::read_to_string(server.workspace(&chat).join("broken.json")).unwrap();
        assert_eq!(written, "{", "the check does not undo the write");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_reaches_the_web_only_when_that_is_on() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("web-{on}"), json!({"enable_web_search": on})).await;
        // An address that the tool refuses by itself, so that no request leaves this computer.
        server.model.push_call("run_code", json!({"code": "return await h.web_open('file:///c:/x');"}));
        let output = tool_outputs(&request_of(&server, &mut chat, "read a page").await);
        assert_eq!(output.contains("must be an http(s) address"), on, "{output}");
        assert_eq!(output.contains("HarnessFeatures::enable_web_search = false"), !on, "{output}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_output_of_a_command_is_folded_only_when_that_is_on() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("fold-{on}"), json!({"enable_bash_compress": on})).await;
        let print = r#"node -e "for(let i=0;i<99;i++)console.log('LINE-'+i+'x'.repeat(80))""#;
        server.model.push_call("bash", json!({"cmd": print}));
        let result = tool_outputs(&request_of(&server, &mut chat, "print a lot").await);
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!((result["compressed"] == true, &result["exit_code"]), (on, &json!(0)), "{result}");
        let output = result["output"].as_str().unwrap();
        assert_eq!(output.contains("LINE-50"), !on, "{output}");
        assert!(output.contains("LINE-0x") && output.contains("LINE-98"), "both ends say the most: {output}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_read_comes_with_a_hint_only_when_that_is_on() {
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("hint-{on}"), json!({"soft_gate": on})).await;
        let lines: String = (1..=210).map(|line| format!("line {line} payload\n")).collect();
        std::fs::write(server.workspace(&chat).join("large.txt"), lines).unwrap();
        server.model.push_call("read", json!({"path": "large.txt"}));
        let outputs = tool_outputs(&request_of(&server, &mut chat, "read it all").await);
        assert_eq!(outputs.contains("_harness_hint"), on);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_squash_puts_a_summary_in_place_of_the_turns_only_when_that_is_on() {
    async fn write(server: &TestServer, chat: &mut Chat, text: &str) {
        let write = format!("return await h.write('squash.txt','{text}',{{force:true}});");
        server.model.push_call("run_code", json!({"code": write}));
        chat.turn(text).await;
    }
    let server = TestServer::start(None).await;
    for on in [false, true] {
        let features = json!({"tool_surface_mode": "compact_2", "enable_rewind_squash": on});
        let mut chat = chat_with(&server, &format!("squash-{on}"), features).await;
        write(&server, &mut chat, "v1").await;
        let target = chat.view("tower").await["active_checkpoint_id"].clone();
        write(&server, &mut chat, "v2").await;
        let squash = json!({
            "session_id": chat.session_id,
            "expected_seq": chat.view("tower").await["view_revision"],
            "mode": "rewind_squash",
            "target_checkpoint_id": target,
            "command": command(),
        });
        let result = chat.call("session.compact", squash).await;
        let outcome = if on { "executed" } else { "skipped_disabled" };
        assert_eq!(result["squash_outcome"]["outcome"], outcome, "{result}");
        let request = request_of(&server, &mut chat, "after it").await;
        assert_eq!(serde_json::to_string(&request.messages).unwrap().contains("system_squash"), on);
    }
}

/// Their behaviour is tested in the crates that read them. Here: the values survive the way through the server,
/// and a limit can be taken back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_that_a_component_behind_the_server_reads_are_kept() {
    let server = TestServer::start(None).await;
    let mut chat = server.chat("kept", "vanilla_classic").await;
    for (name, values) in [
        ("agy_resident", [json!(false), json!(true)]),
        ("enable_turn_quota", [json!(false), json!(true)]),
        ("enable_subagents", [json!(false), json!(true)]),
        ("enable_in_turn_handoff", [json!(false), json!(true)]),
        ("enable_tier2_preflight", [json!(false), json!(true)]),
        ("image_ttl_turns", [json!(1), json!(6)]),
        ("handoff_soft_remind_percent", [json!(70), Value::Null]),
        ("handoff_force_percent", [json!(85), Value::Null]),
    ] {
        for value in values {
            chat.set_features(json!({ name: value })).await;
            assert_eq!(chat.features().await[name], value, "{name}");
        }
    }
}

/// Speaks the protocol of the bridge and cuts the thinking off when it is told to, without Claude Code.
const BRIDGE: &str = r#"
import readline from 'node:readline';
import fs from 'node:fs';
const emit = (message) => console.log(JSON.stringify(message));
const event = (name, data) => emit({ type: 'event', event: name, data });
const sdk = { available: true, resume_session_at_supported: true };
const selfcheck = { sdk, cli: { available: false }, rewind_available: true, preferred_transport: 'sdk', can_tail_strip_thinking: true, warnings: [] };
readline.createInterface({ input: process.stdin }).on('line', (line) => {
  const { id, op, params } = JSON.parse(line);
  const reply = (result) => emit({ type: 'response', id, ok: true, result });
  if (op === 'initialize') return reply({ state: 'Idle', preferred_transport: 'sdk', selfcheck });
  if (op === 'strip_tail') {
    const text = fs.readFileSync(params.transcript_path, 'utf8');
    fs.writeFileSync(params.transcript_path, text.replace('fake-thinking', 'stripped'));
    event('tail_stripped', { changed: true, strippedBlocks: 1, droppedEntries: 0 });
  }
  reply({ accepted: true });
  if (op === 'send_turn') {
    const message = { content: [{ type: 'text', text: 'done' }] };
    event('stream_message', { type: 'assistant', session_id: 'cs-regression', uuid: 'anchor', message });
    event('turn_completed', { session_id: 'cs-regression', safe_rewind_anchor: 'anchor', is_error: false });
    event('state_changed', { to: 'Idle' });
  }
  if (op === 'shutdown') process.exit(0);
});
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_thinking_of_the_last_turn_is_cut_off_only_when_that_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let (script, config_dir) = (dir.path().join("bridge.mjs"), dir.path().join("claude-config"));
    std::fs::write(&script, BRIDGE).unwrap();
    std::fs::create_dir(&config_dir).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        claude_config_dir: Some(config_dir.clone()),
        ..ClaudeBridgeConfig::default()
    }));
    assert!(bridge.startup_self_check().await.can_tail_strip_thinking);
    let server = TestServer::start_with_bridge(dir.path(), None, Some(Arc::clone(&bridge))).await;
    for on in [false, true] {
        let mut chat = chat_with(&server, &format!("tail-{on}"), json!({"enable_thinking_tail_strip": on})).await;
        // Claude Code names the directory after the workspace, which has two spellings on Windows.
        let workspace = server.workspace(&chat);
        let spellings = [workspace.clone(), std::fs::canonicalize(&workspace).unwrap()];
        let transcripts = spellings.map(|workspace| {
            resolve_claude_transcript_path("cs-regression", &workspace, Some(&config_dir)).expect("a transcript")
        });
        for path in &transcripts {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "fake-thinking").unwrap();
        }
        let turn = chat.turn("cut it off").await;
        let cut = transcripts.iter().any(|path| std::fs::read_to_string(path).unwrap() == "stripped");
        assert_eq!(cut, on, "{:?}", turn.events);
    }
    bridge.shutdown(Duration::from_secs(10)).await;
}
