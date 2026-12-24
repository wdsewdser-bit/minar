mod accounts;
mod decoder;
mod history;

use super::history::HistoryConversionStats;
use super::*;
use crate::stream::sse_bytes_to_model_stream_with_idle_timeout;
use crate::stream::{HttpStatusFailure, HttpTransportError};
use crate::RequestProvider;
use bytes::Bytes;
use harness_types::{Block, CallId, Message, ModelEvent, NativeItem, Role};
use harness_types::{DeviceId, MessageId, Provenance, ProviderId, RunId, SessionId, StepId, Tier};
use std::collections::VecDeque;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};

struct VecChunkStream(VecDeque<Result<Bytes, ProviderError>>);

impl futures_core::Stream for VecChunkStream {
    type Item = Result<Bytes, ProviderError>;
    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(self.0.pop_front())
    }
}

async fn next_event(stream: &mut ModelStream) -> Option<Result<ModelEvent, ProviderError>> {
    poll_fn(|cx| stream.as_mut().poll_next(cx)).await
}

fn sample_message(id: &str, seq: u64, role: Role, blocks: Vec<Block>, native_items: Vec<NativeItem>) -> Message {
    Message {
        id: MessageId::new(id),
        seq,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: match role {
            Role::Assistant => Provenance::Model {
                provider_id: ProviderId::new("agy"),
                model_id: "gemini-4-hydrogen".to_owned(),
                tier: Tier::Med,
            },
            _ => Provenance::User { device_id: DeviceId::new("dev-1") },
        },
        is_pinned: false,
        complete: true,
        native_items,
    }
}

fn sample_prepared(
    model_id: &str,
    thinking: ThinkingLevel,
    messages: Vec<Message>,
    tools_schema: Value,
) -> PreparedRequest {
    PreparedRequest {
        session_id: SessionId::new("sess-1"),
        run_id: RunId::new("run-1"),
        step_id: StepId::new("step-1"),
        provider_id: ProviderId::new("agy"),
        model_id: model_id.to_owned(),
        tier: Tier::Med,
        thinking,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: vec!["Layer 1 instructions".to_owned(), "Layer 2 rules".to_owned()],
        messages,
        tools_schema,
        max_output_tokens: 16_384,
    }
}

#[test]
fn model_and_thinking_mapping_and_no_output_cap() {
    assert_eq!(normalize_gemini_model_id("gemini-4-hydrogen-low"), "gemini-4-hydrogen");
    assert_eq!(normalize_gemini_model_id("gemini-4-carbon-high"), "gemini-4-carbon");
    assert_eq!(normalize_gemini_model_id("gemini-4-neon-medium"), "gemini-4-neon");
    assert_eq!(normalize_gemini_model_id("gemini-4-neon"), "gemini-4-neon");
    assert_eq!(normalize_gemini_model_id("gemini-helium-xhigh"), "gemini-helium");
    assert_eq!(normalize_gemini_model_id("gemini-pro-orchestrator-neon"), "gemini-pro-orchestrator-neon");
    assert_eq!(
        resolve_gemini_stream_endpoint("http://127.0.0.1:8790/", "gemini-4-carbon"),
        "http://127.0.0.1:8790/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
    );

    let cfg = GeminiNativeConfig::agy_gateway();
    let provider = GeminiNativeProvider::new(cfg.clone());
    assert!(!provider.capabilities().can_strip_thinking_in_window);
    assert!(!provider.capabilities().can_strip_thinking_mid_tool_loop);
    assert!(!provider.capabilities().reports_cache_write);

    for (level, expected) in [
        (ThinkingLevel::Off, "MINIMAL"),
        (ThinkingLevel::Low, "LOW"),
        (ThinkingLevel::Medium, "MEDIUM"),
        (ThinkingLevel::High, "HIGH"),
        (ThinkingLevel::XHigh, "HIGH"),
        (ThinkingLevel::Max, "HIGH"),
    ] {
        let req = sample_prepared(
            "gemini-4-carbon-high",
            level,
            vec![sample_message("m1", 1, Role::User, vec![Block::Text { text: "hello".to_owned() }], Vec::new())],
            json!({
                "mode": "compact_2",
                "tools": [{
                    "name": "run_code",
                    "description": "Execute JS sandbox",
                    "parameters": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "type": "object",
                        "properties": { "code": { "type": "string" } },
                        "required": ["code"]
                    }
                }]
            }),
        );
        let wire = provider.prepare(req).unwrap();
        assert_eq!(wire.model_id, "gemini-4-carbon");
        assert_eq!(wire.payload.pointer("/generationConfig/thinkingConfig/thinkingLevel"), Some(&json!(expected)));
        // No output token limit of any kind
        assert!(wire.payload.get("maxOutputTokens").is_none());
        assert!(wire.payload.get("max_output_tokens").is_none());
        assert!(wire.payload.pointer("/generationConfig/maxOutputTokens").is_none());
        assert_eq!(
            wire.payload.pointer("/systemInstruction/parts"),
            Some(&json!([
                { "text": "Layer 1 instructions" },
                { "text": "Layer 2 rules" }
            ]))
        );
        assert_eq!(wire.payload.pointer("/tools/0/functionDeclarations/0/name"), Some(&json!("run_code")));
        assert!(wire.payload.pointer("/tools/0/functionDeclarations/0/parametersJsonSchema/$schema").is_some());
        assert!(wire.payload.pointer("/tools/0/functionDeclarations/0/parameters").is_none());
        assert_eq!(wire.payload.pointer("/toolConfig/functionCallingConfig/mode"), Some(&json!("AUTO")));
    }
}
