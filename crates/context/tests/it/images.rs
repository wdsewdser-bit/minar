//! Images age: a window keeps them as they are, the next window gets one line of text instead.

use harness_context::{estimate_block_tokens, fold_expired_images, SandwichInput, DEFAULT_IMAGE_TTL_TURNS};
use harness_types::*;

use crate::support::{assemble_sandwich, make_user_msg, small_input};

fn msg(id: &str, seq: u64, role: Role, blocks: Vec<Block>) -> Message {
    Message { id: MessageId::new(id), role, source: Provenance::CoreSynthetic, ..make_user_msg(seq, blocks) }
}

fn input(window_messages: Vec<Message>) -> SandwichInput {
    SandwichInput {
        features: HarnessFeatures::ultra_saver(),
        core_discipline: "core".into(),
        sealed_layer3_text: Some("sealed".into()),
        window_messages,
        image_ttl_turns: 3,
        ..small_input(RequestCapabilities::native_api(3600))
    }
}

#[test]
fn an_image_folds_into_one_line_after_three_turns() {
    let blob = BlobRef::from_bytes(b"fake-webp-bytes", "image/webp");
    let rev = blob.rev_short.clone();

    // Two turns later it is still an image.
    let msgs_3_turns = vec![
        make_user_msg(1, vec![Block::Image { blob: blob.clone(), alt_text: Some("登录页报错弹窗".to_string()) }]),
        make_user_msg(2, vec![Block::Text { text: "第2轮".to_string() }]),
        make_user_msg(3, vec![Block::Text { text: "第3轮".to_string() }]),
    ];
    let kept = fold_expired_images(&msgs_3_turns, DEFAULT_IMAGE_TTL_TURNS);
    assert!(matches!(kept[0].blocks[0], Block::Image { .. }));

    // In the fourth turn it becomes one line of text.
    let mut msgs_4_turns = msgs_3_turns;
    msgs_4_turns.push(make_user_msg(4, vec![Block::Text { text: "第4轮".to_string() }]));
    let folded = fold_expired_images(&msgs_4_turns, DEFAULT_IMAGE_TTL_TURNS);
    match &folded[0].blocks[0] {
        Block::Text { text } => {
            assert_eq!(text, &format!("[图片附件 #{}: 已在第 #1 轮识别 -> 登录页报错弹窗]", rev));
        }
        other => panic!("expected folded Block::Text, got {:?}", other),
    }
}

#[test]
fn active_window_does_not_rewrite_cached_image_at_ttl_boundary() {
    let image = make_user_msg(
        1,
        vec![Block::Image { blob: BlobRef::from_bytes(b"png", "image/png"), alt_text: Some("picture".into()) }],
    );
    let mut pinned = make_user_msg(
        2,
        vec![Block::Image {
            blob: BlobRef::from_bytes(b"pinned-png", "image/png"),
            alt_text: Some("pinned picture".into()),
        }],
    );
    pinned.is_pinned = true;
    let mut input = input(vec![image.clone(), pinned.clone()]);
    let first = assemble_sandwich(&input);
    let find = |messages: &[Message], id: &MessageId| messages.iter().find(|m| &m.id == id).unwrap().clone();
    assert!(matches!(find(&first.messages, &image.id).blocks[0], Block::Image { .. }));

    // Appending later user turns past image_ttl_turns MUST keep earlier active-window messages
    // 100% byte-identical so live KV-cache prefixes are never invalidated mid-epoch.
    for seq in 3..=7 {
        input.window_messages.push(make_user_msg(seq, vec![Block::Text { text: format!("turn {seq}") }]))
    }
    let later = assemble_sandwich(&input);
    assert_eq!(first.prefix_blob, later.prefix_blob);
    assert_eq!(
        find(&first.messages, &image.id),
        find(&later.messages, &image.id),
        "active-window assembly must never rewrite earlier image messages in place"
    );
    assert_eq!(
        find(&first.messages, &pinned.id),
        find(&later.messages, &pinned.id),
        "pinned image must never be mutated"
    );

    // Explicit window transitions / compaction boundaries still fold expired unpinned images
    // while preserving pinned images.
    let transition = fold_expired_images(&input.window_messages, 3);
    assert!(
        !transition[0].blocks.iter().any(|b| matches!(b, Block::Image { .. })),
        "explicit window transition must fold expired unpinned images"
    );
    assert!(
        matches!(&transition[0].blocks[0], Block::Text { text } if text.contains("图片附件") && text.contains("picture")),
        "expected compact placeholder on transition, got {:?}",
        transition[0].blocks
    );
    assert!(matches!(&transition[1].blocks[0], Block::Image { .. }), "pinned image must survive transition folding");
}

#[test]
fn tool_screenshots_keep_cached_prefix_and_only_fold_at_transition() {
    let image = ToolImage {
        blob: BlobRef::from_bytes(b"pixels", "image/png"),
        path: "saved.png".into(),
        width: 100,
        height: 200,
        drawn: None,
    };
    let result = Block::ToolResult {
        call_id: CallId::new("c"),
        content: "captured".into(),
        is_error: false,
        artifact_ref: None,
        images: vec![image],
    };
    assert!(estimate_block_tokens(&result) >= 1000);
    let mut input = input(vec![
        msg("u", 1, Role::User, vec![Block::Text { text: "screenshot".into() }]),
        msg(
            "a",
            2,
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: CallId::new("c"),
                name: "browser".into(),
                input: serde_json::json!({}),
                rationale: None,
            }],
        ),
        msg("t", 3, Role::Tool, vec![result.clone()]),
    ]);
    let first = assemble_sandwich(&input);
    let select = |m: &[Message]| m.iter().find(|m| m.id == MessageId::new("t")).unwrap().blocks.clone();
    assert_eq!(select(&first.messages), vec![result.clone()]);

    // Within TTL (age = 2 < 3): screenshot stays intact.
    for n in 4..=5 {
        input.window_messages.push(msg(&format!("u{n}"), n, Role::User, vec![Block::Text { text: "next".into() }]));
    }
    let within_ttl = assemble_sandwich(&input);
    assert_eq!(select(&within_ttl.messages), vec![result.clone()]);
    assert_eq!(first.prefix_blob, within_ttl.prefix_blob);

    // Past TTL (age >= 3): active window MUST NOT rewrite earlier tool screenshot bytes
    // (preserving KV-cache prefix immutability mid-epoch).
    for n in 6..=9 {
        input.window_messages.push(msg(&format!("u{n}"), n, Role::User, vec![Block::Text { text: "next".into() }]));
    }
    let later = assemble_sandwich(&input);
    assert_eq!(first.prefix_blob, later.prefix_blob);
    assert_eq!(
        select(&later.messages),
        vec![result],
        "active-window assembly must keep cached tool screenshots byte-identical"
    );

    // Explicit window transitions / compaction boundaries still fold expired screenshots and save tokens.
    let folded = fold_expired_images(&input.window_messages, 3);
    assert!(
        matches!(&folded[2].blocks[0], Block::ToolResult { images, content, .. } if images.is_empty() && content.contains("截图已归档")),
        "transition folding must fold expired tool screenshot: {:?}",
        folded[2].blocks
    );
    assert!(
        estimate_block_tokens(&folded[2].blocks[0]) < 200,
        "folded tool result at transition must dramatically reduce token count"
    );
}

#[test]
fn notes_do_not_age_images_and_folding_them_saves_tokens() {
    let img_blob = BlobRef::from_bytes(b"screenshot-pixels", "image/png");
    let tool_img = ToolImage {
        blob: BlobRef::from_bytes(b"tool-pixels", "image/png"),
        path: "ui.png".into(),
        width: 800,
        height: 600,
        drawn: None,
    };
    let tool_block = Block::ToolResult {
        call_id: CallId::new("shot"),
        content: "captured".into(),
        is_error: false,
        artifact_ref: None,
        images: vec![tool_img],
    };
    let mut pinned_user =
        make_user_msg(2, vec![Block::Image { blob: img_blob.clone(), alt_text: Some("pinned diagram".into()) }]);
    pinned_user.is_pinned = true;

    let mut input = input(vec![
        make_user_msg(1, vec![Block::Image { blob: img_blob, alt_text: Some("old screenshot".into()) }]),
        pinned_user,
        msg("t1", 3, Role::Tool, vec![tool_block]),
        // HarnessNote-only user messages MUST NOT advance user turn count!
        msg("hn1", 4, Role::User, vec![Block::HarnessNote { source: "runtime".into(), text: "note 1".into() }]),
        msg("hn2", 5, Role::User, vec![Block::HarnessNote { source: "runtime".into(), text: "note 2".into() }]),
        msg("hn3", 6, Role::User, vec![Block::HarnessNote { source: "runtime".into(), text: "note 3".into() }]),
    ]);

    let within = assemble_sandwich(&input);
    let prefix_before: Vec<Vec<u8>> = within.messages.iter().map(|m| serde_json::to_vec(m).unwrap()).collect();
    // Only 2 real user turns (u1, u-pin); HarnessNote messages do not age images past TTL=3.
    assert!(matches!(within.messages[0].blocks[0], Block::Image { .. }));
    assert!(matches!(&within.messages[2].blocks[0], Block::ToolResult { images, .. } if images.len() == 1));
    assert_eq!(
        fold_expired_images(&input.window_messages, 3),
        input.window_messages,
        "HarnessNote-only messages must not advance user turn count for transition folding"
    );
    let tokens_before = within.budget.layer4_tokens;

    // Add 3 more real user turns so u1 and t1 age >= 3 turns.
    input.window_messages.push(make_user_msg(7, vec![Block::Text { text: "turn 3".into() }]));
    input.window_messages.push(make_user_msg(8, vec![Block::Text { text: "turn 4".into() }]));
    input.window_messages.push(make_user_msg(9, vec![Block::Text { text: "turn 5".into() }]));

    // Active window MUST remain strictly append-only byte-immutable (never bust KV cache mid-epoch).
    let active_after = assemble_sandwich(&input);
    for (idx, prev_bytes) in prefix_before.iter().enumerate() {
        assert_eq!(
            &serde_json::to_vec(&active_after.messages[idx]).unwrap(),
            prev_bytes,
            "active window message[{idx}] must stay 100% byte-identical across turns"
        );
    }
    assert!(matches!(active_after.messages[0].blocks[0], Block::Image { .. }));
    assert!(matches!(&active_after.messages[2].blocks[0], Block::ToolResult { images, .. } if images.len() == 1));

    // At window transition / compaction boundaries, fold_expired_images folds expired unpinned images.
    let mut transition_input = input.clone();
    transition_input.window_messages = fold_expired_images(&input.window_messages, 3);
    let folded = assemble_sandwich(&transition_input);
    assert!(
        matches!(&folded.messages[0].blocks[0], Block::Text { text } if text.contains("图片附件") && text.contains("old screenshot")),
        "expired Block::Image must fold at window transition"
    );
    assert!(matches!(folded.messages[1].blocks[0], Block::Image { .. }), "pinned Block::Image must never fold");
    assert!(
        matches!(&folded.messages[2].blocks[0], Block::ToolResult { images, content, .. } if images.is_empty() && content.contains("截图已归档")),
        "expired ToolResult images must fold at window transition"
    );
    assert!(estimate_block_tokens(&folded.messages[2].blocks[0]) < 200, "folded tool result must shrink dramatically");
    assert!(
        folded.budget.layer4_tokens + 1_500 < tokens_before,
        "folding 2 expired images at transition must save >1,500 Layer 4 tokens (before={tokens_before}, after={})",
        folded.budget.layer4_tokens
    );
}
