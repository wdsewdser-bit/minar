use harness_context::{assemble_sandwich, fold_expired_images, SandwichInput};
use harness_types::{
    BlobRef, Block, ContextLimits, DeviceId, HarnessFeatures, Message, MessageId, Provenance,
    RequestCapabilities, Role,
};
fn user(seq: u64, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new(format!("u{seq}")),
        seq,
        role: Role::User,
        blocks,
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::User {
            device_id: DeviceId::new("d"),
        },
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }
}
#[test]
fn active_window_does_not_rewrite_cached_image_at_ttl_boundary() {
    let image = user(
        1,
        vec![Block::Image {
            blob: BlobRef::from_bytes(b"png", "image/png"),
            alt_text: Some("picture".into()),
        }],
    );
    let mut pinned = user(
        2,
        vec![Block::Image {
            blob: BlobRef::from_bytes(b"pinned-png", "image/png"),
            alt_text: Some("pinned picture".into()),
        }],
    );
    pinned.is_pinned = true;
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
        window_messages: vec![image.clone(), pinned.clone()],
        prefetched_slices: vec![],
        user_steer_notes: vec![],
        is_first_turn_in_session: false,
        image_ttl_turns: 3,
        extra_tools: vec![],
    };
    let first = assemble_sandwich(&input);
    let find = |messages: &[Message], id: &MessageId| {
        messages.iter().find(|m| &m.id == id).unwrap().clone()
    };
    assert!(matches!(find(&first.messages, &image.id).blocks[0], Block::Image { .. }));

    // Appending later user turns past image_ttl_turns MUST keep earlier active-window messages
    // 100% byte-identical so live KV-cache prefixes are never invalidated mid-epoch.
    for seq in 3..=7 {
        input.window_messages.push(user(
            seq,
            vec![Block::Text {
                text: format!("turn {seq}"),
            }],
        ))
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
        !transition[0]
            .blocks
            .iter()
            .any(|b| matches!(b, Block::Image { .. })),
        "explicit window transition must fold expired unpinned images"
    );
    assert!(
        matches!(&transition[0].blocks[0], Block::Text { text } if text.contains("图片附件") && text.contains("picture")),
        "expected compact placeholder on transition, got {:?}",
        transition[0].blocks
    );
    assert!(
        matches!(&transition[1].blocks[0], Block::Image { .. }),
        "pinned image must survive transition folding"
    );
}
