use harness_types::{CallId, ProviderId, QuotaBucketId, RunId, SessionId, StepId, ThinkingLevel, Tier};
use serde_json::json;

use super::*;

const CODE: &str = "    let range_text = &before_text[range_start..line_offsets[hunk.end]];\n";

fn claude() -> Reader {
    Reader::new("claude-opus-5-6", None)
}

fn message(role: Role, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new("m"),
        seq: 1,
        role,
        blocks,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }
}

fn request(calls: &[(&str, String)]) -> PreparedRequest {
    let mut messages = vec![message(Role::User, vec![Block::Text { text: "Go.".into() }])];
    for (n, (tool, content)) in calls.iter().enumerate() {
        let call_id = CallId::new(format!("call-{n}"));
        let call = Block::ToolUse { call_id: call_id.clone(), name: (*tool).into(), input: json!({}), rationale: None };
        let result = Block::ToolResult {
            call_id,
            content: content.clone(),
            is_error: *tool == "fails",
            artifact_ref: None,
            images: vec![],
        };
        messages.extend([message(Role::Assistant, vec![call]), message(Role::Tool, vec![result])]);
    }
    PreparedRequest {
        session_id: SessionId::new("s"),
        run_id: RunId::new("r"),
        step_id: StepId::new("step"),
        provider_id: ProviderId::new("p"),
        model_id: "claude-opus-5-6".into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("q"),
        system_layers: vec!["The rules.".into()],
        messages,
        tools_schema: json!({"tools": []}),
        max_output_tokens: 256,
    }
}

fn draw(mut request: PreparedRequest, window: u64) -> PreparedRequest {
    draw_texts(&mut request, Some(claude()), Some(window), false, None, |tool| tool == "history");
    request
}

fn draw_programs(mut request: PreparedRequest) -> PreparedRequest {
    draw_texts(&mut request, Some(claude()), Some(1_000_000), true, None, |tool| tool == "history");
    request
}

/// Calls of `run_code` with these programs, each with this result.
fn programs(calls: &[(&str, &str)]) -> PreparedRequest {
    let results: Vec<_> = calls.iter().map(|(_, result)| ("run_code", (*result).to_owned())).collect();
    let mut request = request(&results);
    let inputs = request.messages.iter_mut().flat_map(|message| &mut message.blocks).filter_map(|block| match block {
        Block::ToolUse { input, .. } => Some(input),
        _ => None,
    });
    for (input, (code, _)) in inputs.zip(calls) {
        *input = json!({ "code": code });
    }
    request
}

fn codes(request: &PreparedRequest) -> Vec<String> {
    let blocks = request.messages.iter().flat_map(|message| &message.blocks);
    blocks
        .filter_map(|block| match block {
            Block::ToolUse { input, .. } => input["code"].as_str().map(str::to_owned),
            _ => None,
        })
        .collect()
}

#[test]
fn a_long_program_that_worked_is_shown_above_what_it_printed() {
    let long = CODE.repeat(100);
    let mut request = programs(&[(&long, "ok"), (&long, &long), ("print(1)", "ok")]);
    request.messages[1].native_items = vec![harness_types::NativeItem {
        backend: "gemini".into(),
        kind: "part".into(),
        payload: json!({"functionCall": {"name": "run_code", "args": {"code": long}}}),
    }];
    let drawn = draw_programs(request.clone());
    assert_eq!(codes(&drawn), [PROGRAM_IN_PICTURES, PROGRAM_IN_PICTURES, "print(1)"]);
    assert_eq!(drawn.messages[1].native_items[0].payload["functionCall"]["args"]["code"], PROGRAM_IN_PICTURES);

    let results = results(&drawn);
    assert!(results[0].0.starts_with(PROGRAM_NOTE), "{}", results[0].0);
    assert!(results[0].0.ends_with(&format!("{PRINTED_NOTE}\nok")), "{}", results[0].0);
    let (program, printed) = results[1].0.split_once(PRINTED_NOTE).expect("two parts");
    assert!(program.starts_with(PROGRAM_NOTE) && printed.contains(RESULT_NOTE));
    assert_eq!(results[1].1, 2 * results[0].1);
    // The same history gives the same bytes.
    assert_eq!(json!(draw_programs(request.clone()).messages), json!(drawn.messages));
    // Without the option the programs stay as they were written.
    assert_eq!(codes(&draw(request, 1_000_000)), [long.as_str(), long.as_str(), "print(1)"]);
}

/// Models copy what most of their earlier calls look like.
#[test]
fn a_program_of_common_length_stays_text() {
    let common = CODE.repeat(60);
    assert!(super::super::draw(&common, claude()).is_some(), "pictures of it would be cheaper");
    assert_eq!(codes(&draw_programs(programs(&[(&common, "ok")]))), [common]);
}

#[test]
fn a_program_stays_text_after_an_error_and_without_a_result() {
    let long = CODE.repeat(100);
    let mut failed = programs(&[(&long, "boom")]);
    let mut unanswered = programs(&[(&long, "ok")]);
    unanswered.messages.pop();
    let Block::ToolResult { is_error, .. } = &mut failed.messages[2].blocks[0] else { panic!("a result") };
    *is_error = true;
    for request in [failed, unanswered] {
        assert_eq!(codes(&draw_programs(request)), [long.as_str()]);
    }
}

/// What each result says beside its pictures, and how many it has.
fn results(request: &PreparedRequest) -> Vec<(String, usize)> {
    let blocks = request.messages.iter().flat_map(|message| &message.blocks);
    let result = blocks.filter_map(|block| match block {
        Block::ToolResult { content, images, .. } => {
            let beside = images.first().and_then(|image| image.drawn.as_deref()).map_or(content, |drawn| &drawn.above);
            Some((beside.to_owned(), images.len()))
        }
        _ => None,
    });
    result.collect()
}

#[test]
fn large_results_become_pictures_and_the_history_keeps_their_text() {
    let long = CODE.repeat(100);
    let calls = [
        ("run_code", "short".to_owned()),
        ("run_code", format!("{long}[run_code] return: 7")),
        ("read", long.clone()),
        ("run_code", "short".to_owned()),
        ("history", long.clone()),
        ("fails", long.clone()),
    ];
    let drawn = draw(request(&calls), 1_000_000);
    let told = results(&drawn);
    assert_eq!(told[0], ("short".into(), 0));
    assert!(told[1].0.starts_with(RESULT_NOTE) && told[1].0.contains("A grey ¶"));
    assert!(told[1].0.ends_with("\n[run_code] return: 7"));
    assert_eq!(told[2], (RESULT_NOTE.into(), 1), "each rule once");
    assert_eq!(told[3], (format!("short\n{WORK_FROM_MEMORY}"), 0));
    assert_eq!(told[4..], [(long.clone(), 0), (long.clone(), 0)]);
    let Block::ToolResult { content, images, .. } = &drawn.messages[6].blocks[0] else { panic!("a result") };
    assert_eq!(content, &long, "for a model that gets no pictures");
    assert_eq!(images[0].path, "text of call-2, page 1");
    let png = page(&images[0].blob).unwrap();
    assert_eq!(BlobRef::from_bytes(&png, "image/png"), images[0].blob);
}

#[test]
fn behind_the_pictures_of_a_short_output_stands_to_edit_from_memory() {
    let (short, long) = (CODE.repeat(12), CODE.repeat(100));
    let drawn = draw(request(&[("run_code", short.clone()), ("read", short), ("run_code", long)]), 1_000_000);
    let blocks = drawn.messages.iter().flat_map(|message| &message.blocks);
    let below: Vec<_> = blocks
        .filter_map(|block| match block {
            Block::ToolResult { images, .. } => Some(images[0].drawn.as_ref().expect("a drawn text").below),
            _ => None,
        })
        .collect();
    assert_eq!(below, [Some(WORK_FROM_MEMORY), None, None]);
}

#[test]
fn a_longer_request_begins_with_the_same_messages() {
    let long = |n: usize| format!("{n}\n{}", CODE.repeat(100));
    let mut calls: Vec<_> = (0..6).map(|n| ("read", long(n))).collect();
    let before = draw(request(&calls), 1_000_000);
    calls.push(("read", long(6)));
    let after = draw(request(&calls), 1_000_000);
    assert_eq!(after.messages[..before.messages.len()], before.messages);
}

#[test]
fn what_no_longer_fits_stays_text() {
    let calls: Vec<_> = (0..100).map(|n| ("read", format!("{n}\n{}", CODE.repeat(60)))).collect();
    let pages = |window| results(&draw(request(&calls), window)).iter().map(|(_, pages)| pages).sum::<usize>();
    assert_eq!((pages(200_000), pages(400_000)), (80, 100));
}

#[test]
fn the_overview_of_a_window_becomes_its_first_message() {
    let said = "[#7 USER] Keep the exact words.";
    let tower =
        format!("[L3.1 notes]\n- 📌 [PIN:1] pinned\n{}{said}\n", "[#5 ASSISTANT] read and changed files\n".repeat(200));
    let mut request = request(&[("read", CODE.repeat(100))]);
    request.system_layers.push(tower);
    let drawn = draw(request, 1_000_000);
    let layer = &drawn.system_layers[1];
    assert!(layer.contains(said) && layer.contains("pinned") && layer.ends_with(OVERVIEW_IN_PICTURES));
    assert!(!layer.contains("ASSISTANT"));
    let [Block::Text { text }, Block::Image { blob, .. }, ..] = &drawn.messages[0].blocks[..] else {
        panic!("{:?}", drawn.messages[0])
    };
    assert!(text.starts_with(OVERVIEW_LABEL) && text.contains("A grey ¶"));
    assert!(page(blob).is_some());
    assert_eq!(results(&drawn)[0].0.matches('¶').count(), 0, "the overview told how to read pictures");
}

#[test]
fn handoff_archive_is_opt_in_exact_source_and_stable_on_wire() {
    let archive = CODE.repeat(130);
    let original = format!("Exact task and standing.\n{archive}");
    let mut input = request(&[]);
    input.messages.push(message(
        Role::User,
        vec![Block::HarnessNote { source: "context_window".into(), text: original.clone() }],
    ));
    let reader = claude();
    let plan = super::super::handoff::Plan::new(&original, "Exact task and standing.".into(), archive, reader).unwrap();
    let mut off = input.clone();
    draw_texts(&mut off, None, Some(128_000), false, None, |tool| tool == "ledger_read");
    assert_eq!(input.messages, off.messages);
    let mut on = input.clone();
    draw_texts(&mut on, None, Some(128_000), false, Some(std::slice::from_ref(&plan)), |tool| tool == "ledger_read");
    let blocks = &on.messages.last().unwrap().blocks;
    assert!(blocks.iter().any(|block| matches!(block, Block::Image { .. })));
    assert!(
        matches!(&blocks[0],Block::HarnessNote { text, .. } if text.contains("Exact task and standing.") && !text.contains(CODE.trim()))
    );
    let mut again = input.clone();
    draw_texts(&mut again, None, Some(128_000), false, Some(std::slice::from_ref(&plan)), |tool| tool == "ledger_read");
    assert_eq!(again.messages, on.messages, "same note and pinned render plan stay byte stable");
    assert!(matches!(&input.messages.last().unwrap().blocks[0],Block::HarnessNote { text, .. } if text == &original));

    let mut unrelated = input.clone();
    let Block::HarnessNote { text, .. } = &mut unrelated.messages.last_mut().unwrap().blocks[0] else { panic!() };
    text.push_str("changed");
    let expected = unrelated.messages.clone();
    draw_texts(&mut unrelated, None, Some(128_000), false, Some(&[plan]), |tool| tool == "ledger_read");
    assert_eq!(unrelated.messages, expected, "different hash falls back to exact original");
}

#[test]
fn large_exact_ledger_lookup_stays_text_on_native_wire() {
    let keys = json!({"keys":(0..80).map(|n|format!("exact-stored-key-{n:03}-{}",CODE.repeat(2))).collect::<Vec<_>>()});
    let original = keys.to_string();
    let mut input = request(&[("ledger_read", original.clone())]);
    draw_texts(&mut input, Some(claude()), Some(128_000), false, None, crate::bridge_mcp::window::tool);
    assert_eq!(results(&input), [(original, 0)]);
}
