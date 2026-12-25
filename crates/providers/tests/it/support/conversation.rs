//! Messages and requests for tests that only care about a part of them.

use harness_types::{
    Block, DeviceId, Message, MessageId, PreparedRequest, Provenance, ProviderId, QuotaBucketId, Role, RunId,
    SessionId, StepId, ThinkingLevel, Tier,
};
use serde_json::json;

pub fn message(role: Role, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId::new("m"),
        seq: 1,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::User { device_id: DeviceId::new("device") },
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}

/// Asks for no thinking, has no tools and no system text.
pub fn request(provider: &str, model: &str, messages: Vec<Message>) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("session"),
        run_id: RunId::new("run"),
        step_id: StepId::new("step"),
        provider_id: ProviderId::new(provider),
        model_id: model.to_owned(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("bucket"),
        system_layers: Vec::new(),
        messages,
        tools_schema: json!([]),
        max_output_tokens: 32_000,
    }
}
