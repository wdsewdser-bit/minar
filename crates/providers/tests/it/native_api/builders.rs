//! Configurations with a dummy key, messages and requests.

use std::collections::HashMap;
use std::sync::Arc;

use harness_providers::{AnthropicConfig, ChatCompletionsConfig, ImageResolver, ResponsesConfig};
use harness_types::features::tool_surface;
use harness_types::{
    BlobRef, Block, CallId, DeviceId, Message, MessageId, NativeItem, PreparedRequest, Provenance, ProviderError,
    ProviderId, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel, Tier, ToolSurfaceMode,
};
use serde_json::json;

pub const DUMMY_TEST_KEY: &str = "sk-test-dummy-000000";

pub struct MapImageResolver {
    blobs: HashMap<String, Vec<u8>>,
}

impl MapImageResolver {
    pub fn with_blob(blob: &BlobRef, bytes: &[u8]) -> Arc<Self> {
        let mut blobs = HashMap::new();
        blobs.insert(blob.blake3.clone(), bytes.to_vec());
        Arc::new(Self { blobs })
    }
}

impl ImageResolver for MapImageResolver {
    fn resolve(&self, blob: &BlobRef) -> Result<Vec<u8>, ProviderError> {
        self.blobs.get(&blob.blake3).cloned().ok_or_else(|| ProviderError::CapabilityUnsupported {
            capability: format!("image blob {} missing", blob.rev_short),
        })
    }
}

pub fn anthropic_test_config() -> AnthropicConfig {
    let mut cfg = AnthropicConfig::default();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

pub fn responses_test_config() -> ResponsesConfig {
    let mut cfg = ResponsesConfig::default();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

pub fn openai_chat_test_config() -> ChatCompletionsConfig {
    let mut cfg = ChatCompletionsConfig::openai();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

pub fn deepseek_chat_test_config() -> ChatCompletionsConfig {
    let mut cfg = ChatCompletionsConfig::deepseek();
    cfg.api_key = Some(DUMMY_TEST_KEY.to_owned());
    cfg
}

pub fn sample_message(id: &str, seq: u64, role: Role, blocks: Vec<Block>, complete: bool, is_pinned: bool) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: match role {
            Role::User | Role::Tool => Provenance::User { device_id: DeviceId::new("dev_local") },
            Role::Assistant => Provenance::Model {
                provider_id: ProviderId::new("anthropic"),
                model_id: "claude-opus-5-5".to_owned(),
                tier: Tier::High,
            },
            Role::System => Provenance::CoreSynthetic,
        },
        is_pinned,
        complete,
        native_items: Vec::new(),
    }
}

pub fn base_prepared_request(provider: &str, model: &str) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("sess_w07"),
        run_id: RunId::new("run_01"),
        step_id: StepId::new("step_01"),
        provider_id: ProviderId::new(provider),
        model_id: model.to_owned(),
        tier: Tier::High,
        thinking: ThinkingLevel::High,
        quota_bucket_id: QuotaBucketId::new(""),
        system_layers: vec![
            "Layer 1: core discipline".to_owned(),
            "Layer 2: project anchor".to_owned(),
            "Layer 3: handoff base".to_owned(),
        ],
        messages: vec![
            sample_message(
                "m1",
                1,
                Role::User,
                vec![Block::Text { text: "Inspect Cargo.toml".to_owned() }],
                true,
                false,
            ),
            sample_message(
                "m2",
                2,
                Role::Assistant,
                vec![
                    Block::Reasoning { text: "historical thought".to_owned(), signature: Some("sig_hist".to_owned()) },
                    Block::Text { text: "Reading Cargo.toml".to_owned() },
                ],
                true,
                false,
            ),
            sample_message("m3", 3, Role::User, vec![Block::Text { text: "Continue".to_owned() }], false, false),
        ],
        tools_schema: tool_surface(ToolSurfaceMode::Compact2),
        max_output_tokens: 32_000,
    }
}

/// A tool step of a reasoning model, as the runtime stores it.
pub fn reasoning_step(seq: u64, provider_id: &str) -> Message {
    let rationale = format!("tool rationale {seq}");
    let call = Block::ToolUse {
        call_id: CallId::new(format!("call-{seq}")),
        name: "run_code".into(),
        input: json!({"rationale": rationale}),
        rationale: Some(rationale),
    };
    let mut msg = sample_message("assistant", seq, Role::Assistant, vec![call], true, false);
    let native = |kind: &str, payload| NativeItem { backend: "responses".into(), kind: kind.into(), payload };
    msg.native_items = vec![
        native("request_backend", json!({ "provider_id": provider_id })),
        native("reasoning", json!({"id": format!("rs_{seq}"), "encrypted_content": format!("enc-{seq}")})),
    ];
    msg
}

pub fn tool_result(seq: u64, role: Role) -> Message {
    let result = Block::ToolResult {
        call_id: CallId::new(format!("call-{}", seq - 1)),
        content: "ok".into(),
        is_error: false,
        images: Vec::new(),
        artifact_ref: None,
    };
    sample_message("result", seq, role, vec![result], true, false)
}

pub fn user_text(seq: u64) -> Message {
    sample_message("user", seq, Role::User, vec![Block::Text { text: format!("turn {seq}") }], true, false)
}
