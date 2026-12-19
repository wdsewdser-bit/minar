use harness_context::{
    assemble_sandwich, estimate_block_tokens, fold_expired_images, SandwichInput,
};
use harness_types::*;
fn msg(id: &str, seq: u64, role: Role, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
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
#[test]
fn tool_screenshots_keep_cached_prefix_and_only_fold_at_transition() {
    let image = ToolImage {
        blob: BlobRef::from_bytes(b"pixels", "image/png"),
        path: "saved.png".into(),
        width: 100,
        height: 200,
    };
    let result = Block::ToolResult {
        call_id: CallId::new("c"),
        content: "captured".into(),
        is_error: false,
        artifact_ref: None,
        images: vec![image],
    };
    assert!(estimate_block_tokens(&result) >= 1000);
    let mut input = SandwichInput {
        epoch_no: 1,
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(3600),
        limits: ContextLimits::default(),
        model_window: 200000,
        max_output_reserve: 4096,
        core_discipline: "core".into(),
        project_instructions: String::new(),
        directory_tree: String::new(),
        mcp_skills_index: vec![],
        available_tier_models: Default::default(),
        sealed_layer3_text: Some("sealed".into()),
        skeletal_tower: None,
        window_messages: vec![
            msg(
                "u",
                1,
                Role::User,
                vec![Block::Text {
                    text: "screenshot".into(),
                }],
            ),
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
        ],
        prefetched_slices: vec![],
        user_steer_notes: vec![],
        is_first_turn_in_session: false,
        image_ttl_turns: 3,
        extra_tools: vec![],
    };
    let first = assemble_sandwich(&input);
    let select = |m: &[Message]| {
        m.iter()
            .find(|m| m.id == MessageId::new("t"))
            .unwrap()
            .blocks
            .clone()
    };
    assert_eq!(select(&first.messages), vec![result.clone()]);

    // Within TTL (age = 2 < 3): screenshot stays intact.
    for n in 4..=5 {
        input.window_messages.push(msg(
            &format!("u{n}"),
            n,
            Role::User,
            vec![Block::Text {
                text: "next".into(),
            }],
        ));
    }
    let within_ttl = assemble_sandwich(&input);
    assert_eq!(select(&within_ttl.messages), vec![result.clone()]);
    assert_eq!(first.prefix_blob, within_ttl.prefix_blob);

    // Past TTL (age >= 3): active window MUST NOT rewrite earlier tool screenshot bytes
    // (preserving KV-cache prefix immutability mid-epoch).
    for n in 6..=9 {
        input.window_messages.push(msg(
            &format!("u{n}"),
            n,
            Role::User,
            vec![Block::Text {
                text: "next".into(),
            }],
        ));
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
