//! Live smoke test against local `sidecars/agy-gateway` (127.0.0.1:8790).
//! Run manually after starting sidecar:
//! `cargo test -p harness-providers --test agy_gateway_live -- --ignored --nocapture`

use std::future::poll_fn;

use harness_providers::gemini_native::{GEMINI_CONTENT_PART_KIND, GEMINI_NATIVE_BACKEND};
use harness_providers::{GeminiNativeConfig, GeminiNativeProvider, ModelStream, RequestProvider};
use harness_types::{
    Block, CallId, DeviceId, Message, MessageId, ModelEvent, NativeItem, PreparedRequest,
    Provenance, ProviderId, QuotaBucketId, Role, RunId, SessionId, StepId, ThinkingLevel, Tier,
    TokenUsage,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

async fn drain_stream(
    mut stream: ModelStream,
) -> (
    String,
    String,
    Vec<(CallId, String, Value)>,
    Vec<NativeItem>,
    Option<TokenUsage>,
) {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    let mut native_items = Vec::new();
    let mut usage_out = None;

    while let Some(item) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        match item.expect("live gateway stream event failed") {
            ModelEvent::TextDelta { text: delta } => text.push_str(&delta),
            ModelEvent::ReasoningDelta { text: delta } => reasoning.push_str(&delta),
            ModelEvent::ToolCall {
                call_id,
                name,
                input,
            } => calls.push((call_id, name, input)),
            ModelEvent::NativeItemCaptured { item } => native_items.push(item),
            ModelEvent::Usage { usage } => usage_out = Some(usage),
            ModelEvent::PartialUsage { .. }
            | ModelEvent::ContextSnapshot { .. } | ModelEvent::RequestCacheUsage { .. }
            | ModelEvent::ThinkingProgress { .. }
            | ModelEvent::Finished { .. } => {}
        }
    }
    (text, reasoning, calls, native_items, usage_out)
}

fn msg(
    id: &str,
    seq: u64,
    role: Role,
    blocks: Vec<Block>,
    native_items: Vec<NativeItem>,
) -> Message {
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
                tier: Tier::Low,
            },
            _ => Provenance::User {
                device_id: DeviceId::new("live-smoke"),
            },
        },
        is_pinned: false,
        complete: true,
        native_items,
    }
}

#[tokio::test]
#[ignore = "requires local sidecars/agy-gateway running on 127.0.0.1:8790"]
async fn live_two_turn_tool_call_signature_roundtrip_and_cache_usage() {
    let provider = GeminiNativeProvider::new(GeminiNativeConfig::agy_gateway_from_env());

    // Construct >1200 tokens of deterministic system prefix so Gemini implicit prefix caching (>=1024 tokens) can engage.
    let mut prefix_lines = Vec::new();
    for i in 1..=140 {
        prefix_lines.push(format!(
            "Rule {i:03}: Preserve exact tool call arguments, opaque thought signatures, and deterministic verification discipline across every turn."
        ));
    }
    let system_layers = vec![prefix_lines.join("\n")];

    let tools_schema = json!({
        "mode": "compact_2",
        "tools": [{
            "name": "probe",
            "description": "Read-only diagnostic probe returning a structured integer payload.",
            "parameters": {
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {
                    "value": { "type": "integer", "description": "Integer probe argument" }
                },
                "required": ["value"]
            }
        }]
    });

    let mut history = vec![msg(
        "u1",
        1,
        Role::User,
        vec![Block::Text {
            text: "Call the `probe` tool once with `value: 815`. After receiving the tool result, state the returned secret_code in one short sentence.".to_owned(),
        }],
        Vec::new(),
    )];

    // Round 1, Step 1: expect signed functionCall
    let req1 = PreparedRequest {
        session_id: SessionId::new("live-gw-sess"),
        run_id: RunId::new("run-1"),
        step_id: StepId::new("step-1"),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen".to_owned(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: system_layers.clone(),
        messages: history.clone(),
        tools_schema: tools_schema.clone(),
        max_output_tokens: 16_384,
    };
    let wire1 = provider.prepare(req1).expect("prepare step 1");
    let stream1 = provider
        .start(wire1, CancellationToken::new())
        .await
        .expect("start step 1");
    let (text1, reasoning1, calls1, native1, usage1) = drain_stream(stream1).await;
    let usage1 = usage1.expect("step 1 usage");
    println!("=== Step 1 usage: {usage1:?}, calls: {calls1:?} ===");

    assert_eq!(calls1.len(), 1, "expected 1 tool call, got {calls1:?}");
    assert_eq!(calls1[0].1, "probe");
    assert_eq!(calls1[0].2["value"], json!(815));

    let has_sig = native1.iter().any(|item| {
        item.backend == GEMINI_NATIVE_BACKEND
            && item.kind == GEMINI_CONTENT_PART_KIND
            && item
                .payload
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
    });
    assert!(has_sig, "expected non-empty thoughtSignature in native_items: {native1:?}");

    let mut a1_blocks = Vec::new();
    if !reasoning1.is_empty() {
        a1_blocks.push(Block::Reasoning {
            text: reasoning1,
            signature: None,
        });
    }
    if !text1.is_empty() {
        a1_blocks.push(Block::Text { text: text1 });
    }
    a1_blocks.push(Block::ToolUse {
        call_id: calls1[0].0.clone(),
        name: calls1[0].1.clone(),
        input: calls1[0].2.clone(),
        rationale: None,
    });
    let persisted_a1: Message = serde_json::from_str(
        &serde_json::to_string(&msg("a1", 2, Role::Assistant, a1_blocks, native1)).unwrap(),
    )
    .unwrap();
    history.push(persisted_a1);

    history.push(msg(
        "t1",
        3,
        Role::Tool,
        vec![Block::ToolResult {
            images: Vec::new(),
            call_id: calls1[0].0.clone(),
            content: json!({ "value": 815, "secret_code": "ORBIT-815" }).to_string(),
            is_error: false,
            artifact_ref: None,
        }],
        Vec::new(),
    ));

    // Round 1, Step 2: replay signed functionCall + functionResponse -> expect final answer
    let req2 = PreparedRequest {
        session_id: SessionId::new("live-gw-sess"),
        run_id: RunId::new("run-1"),
        step_id: StepId::new("step-2"),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen".to_owned(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: system_layers.clone(),
        messages: history.clone(),
        tools_schema: tools_schema.clone(),
        max_output_tokens: 16_384,
    };
    let wire2 = provider.prepare(req2).expect("prepare step 2");
    let stream2 = provider
        .start(wire2, CancellationToken::new())
        .await
        .expect("start step 2");
    let (text2, reasoning2, calls2, native2, usage2) = drain_stream(stream2).await;
    let usage2 = usage2.expect("step 2 usage");
    println!("=== Step 2 text: {text2:?}, usage: {usage2:?} ===");
    assert!(calls2.is_empty(), "expected final text on step 2, got calls {calls2:?}");
    assert!(
        text2.contains("ORBIT-815") || text2.contains("815"),
        "unexpected step 2 text: {text2}"
    );

    let mut a2_blocks = Vec::new();
    if !reasoning2.is_empty() {
        a2_blocks.push(Block::Reasoning {
            text: reasoning2,
            signature: None,
        });
    }
    a2_blocks.push(Block::Text { text: text2 });
    history.push(msg("a2", 4, Role::Assistant, a2_blocks, native2));

    // Round 2: second user turn replaying full multi-step signed history
    history.push(msg(
        "u2",
        5,
        Role::User,
        vec![Block::Text {
            text: "Do not call any tools. Repeat the exact secret_code from earlier.".to_owned(),
        }],
        Vec::new(),
    ));
    let req3 = PreparedRequest {
        session_id: SessionId::new("live-gw-sess"),
        run_id: RunId::new("run-2"),
        step_id: StepId::new("step-1"),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen".to_owned(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers,
        messages: history,
        tools_schema,
        max_output_tokens: 16_384,
    };
    let wire3 = provider.prepare(req3).expect("prepare round 2");
    let stream3 = provider
        .start(wire3, CancellationToken::new())
        .await
        .expect("start round 2");
    let (text3, _, calls3, _, usage3) = drain_stream(stream3).await;
    let usage3 = usage3.expect("round 2 usage");
    println!("=== Round 2 text: {text3:?}, usage: {usage3:?} ===");
    assert!(calls3.is_empty());
    assert!(text3.contains("ORBIT-815"), "expected ORBIT-815 in round 2: {text3}");
    println!(
        "=== Cache summary: step1_cache_read={}, step2_cache_read={}, round2_cache_read={} ===",
        usage1.cache_read_tokens, usage2.cache_read_tokens, usage3.cache_read_tokens
    );
}
