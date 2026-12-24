//! Messages and checks that several topics share.

use std::collections::BTreeMap;

use harness_context::{
    assemble_sandwich_with_prefix_and_patch, effective_context_limit, evaluate_handoff_at_limit,
    strip_historical_thinking, AssembledContext, HandoffDecision, SandwichInput, DEFAULT_IMAGE_TTL_TURNS,
};
use harness_types::backend::RequestCapabilities;
use harness_types::features::{ContextLimits, HarnessFeatures};
use harness_types::ids::{DeviceId, MessageId};
use harness_types::message::{BlobRef, Block, Message, Provenance, Role};
use serde::Serialize;
use serde_json::Value;

pub(crate) fn make_user_msg(seq: u64, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId(format!("msg_{}", seq)),
        seq,
        role: Role::User,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::User { device_id: DeviceId("dev_1".to_string()) },
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}

pub(crate) fn make_assistant_msg(seq: u64, blocks: Vec<Block>, complete: bool) -> Message {
    Message {
        id: MessageId(format!("msg_{}", seq)),
        seq,
        role: Role::Assistant,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete,
        native_items: Vec::new(),
    }
}

/// Stored sessions find their old prompt by these hashes, so they must stay the hash of exactly this JSON.
pub(crate) fn assert_blobs_hash_the_request(request: &AssembledContext) {
    #[derive(Serialize)]
    struct Prefix<'a> {
        epoch_no: u64,
        system_layers: &'a [String],
        tools_schema: &'a Value,
    }
    #[derive(Serialize)]
    struct Envelope<'a> {
        epoch_no: u64,
        system_layers: &'a [String],
        tools_schema: &'a Value,
        messages: &'a [Message],
    }
    let AssembledContext { epoch_no, system_layers, tools_schema, messages, .. } = request;
    let blob = |bytes: Vec<u8>| BlobRef::from_bytes(&bytes, "application/json");
    let prefix = Prefix { epoch_no: *epoch_no, system_layers, tools_schema };
    let envelope = Envelope { epoch_no: *epoch_no, system_layers, tools_schema, messages };
    assert_eq!(request.prefix_blob, blob(serde_json::to_vec(&prefix).unwrap()));
    assert_eq!(request.canonical_blob, blob(serde_json::to_vec(&envelope).unwrap()));
}

pub(crate) fn without_historical_thinking(
    messages: &[Message],
    features: &HarnessFeatures,
    capabilities: &RequestCapabilities,
) -> Vec<Message> {
    let mut messages = messages.to_vec();
    strip_historical_thinking(&mut messages, features, capabilities);
    messages
}

/// A small request; a test overrides the fields it is about.
pub(crate) fn small_input(capabilities: RequestCapabilities) -> SandwichInput {
    SandwichInput {
        epoch_no: 1,
        features: HarnessFeatures::default(),
        capabilities,
        limits: ContextLimits::default(),
        model_window: 200_000,
        max_output_reserve: 4096,
        core_discipline: "keep evidence".into(),
        project_instructions: String::new(),
        directory_tree: String::new(),
        mcp_skills_index: vec![],
        available_tier_models: BTreeMap::new(),
        sealed_layer3_text: None,
        skeletal_tower: None,
        window_messages: vec![make_user_msg(1, vec![Block::Text { text: "ask".into() }])],
        prefetched_slices: vec![],
        user_steer_notes: vec![],
        is_first_turn_in_session: false,
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        extra_tools: vec![],
    }
}

/// The request of a window whose layers and catalog are not locked yet.
pub(crate) fn assemble_sandwich(input: &SandwichInput) -> AssembledContext {
    assemble_sandwich_with_prefix_and_patch(input.clone(), None, None, |_| {})
}

/// The decision for a model window, without the reserve of the limits.
pub(crate) fn evaluate_handoff(
    limits: &ContextLimits,
    capabilities: &RequestCapabilities,
    features: &HarnessFeatures,
    model_window: u64,
    max_output_reserve: u64,
    current_usage_tokens: u64,
    idle_secs: u64,
) -> HandoffDecision {
    let effective_limit = effective_context_limit(limits, model_window, max_output_reserve);
    evaluate_handoff_at_limit(limits, capabilities, features, effective_limit, current_usage_tokens, idle_secs)
}
