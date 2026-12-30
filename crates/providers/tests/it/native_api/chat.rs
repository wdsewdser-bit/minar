//! The Chat Completions API and its dialects.

use harness_providers::{
    resolve_quota_bucket, AnthropicProvider, CapabilityTable, ChatCompletionsConfig, ChatCompletionsProvider,
    HttpStatusFailure, HttpTransportError, RequestProvider, ResponsesProvider,
};
use harness_types::{
    BlobRef, Block, CallId, ModelEvent, ProviderError, ProviderId, QuotaBucketId, Role, ThinkingLevel,
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::builders::{
    anthropic_test_config, base_prepared_request, deepseek_chat_test_config, openai_chat_test_config, reasoning_step,
    responses_test_config, sample_message, tool_result, user_text, MapImageResolver,
};
use crate::support::fake_transport::FakeTransport;
use crate::support::recorded_streams::{collect_model_events, in_chunks, recorded};

#[tokio::test]
async fn chat_answers_although_the_model_takes_no_pictures() {
    let blob = BlobRef::from_bytes(b"pixels", "image/png");
    let resolver = MapImageResolver::with_blob(&blob, b"pixels");
    let screenshot = harness_types::ToolImage { blob, path: "shot.png".into(), width: 8, height: 4, drawn: None };
    let beside = harness_types::BesidePictures { above: "Read the picture.".into(), below: None };
    let page = harness_types::ToolImage { drawn: Some(beside.into()), ..screenshot.clone() };
    let mut result = tool_result(3, Role::Tool);
    let Block::ToolResult { images, content, .. } = &mut result.blocks[0] else { panic!("a result") };
    images.extend([page, screenshot]);
    let text = content.clone();
    let mut req = base_prepared_request("custom", "some-model");
    req.messages = vec![user_text(1), reasoning_step(2, "custom"), result];

    let refusal = r#"{"error":{"message":"messages[4].content must be a string","type":"invalid_request_error"}}"#;
    let refusal = HttpStatusFailure { status: 400, retry_after_ms: None, body: refusal.into() };
    let answer =
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n";
    let transport = FakeTransport::new([Err(HttpTransportError::Status(refusal)), in_chunks(answer, 64)]);
    let provider = ChatCompletionsProvider::with_transport(openai_chat_test_config(), transport.clone())
        .with_image_resolver(resolver);
    let wire = provider.prepare(req.clone()).unwrap();
    let events = collect_model_events(provider.start(wire, CancellationToken::new()).await.unwrap()).await;
    assert_eq!(events.first(), Some(&Ok(ModelEvent::TextDelta { text: "answer".into() })));
    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let roles = |body: &Value| -> Vec<String> {
        let messages = body["messages"].as_array().unwrap().iter();
        messages.map(|message| message["role"].as_str().unwrap().to_owned()).collect()
    };
    let sent: Vec<_> = transport.requests().iter().map(|request| roles(&request.body.json())).collect();
    let text_only = vec!["system", "user", "assistant", "tool"];
    assert_eq!(sent, [[text_only.clone(), vec!["user"]].concat(), text_only.clone()]);
    let told = |body: &Value| body["messages"][3]["content"].as_str().unwrap().to_owned();
    let sent = transport.requests();
    assert!(told(&sent[0].body.json()).starts_with("Read the picture.\n截图已保存：shot.png"));
    let without = told(&sent[1].body.json());
    assert!(
        without.starts_with(&text)
            && without.ends_with("模型不可见")
            && without.lines().count() == text.lines().count() + 1
    );
    assert_eq!(roles(&provider.prepare(req.clone()).unwrap().payload), text_only, "remembered for this model");
    req.model_id = "other-model".into();
    assert_eq!(roles(&provider.prepare(req).unwrap().payload).len(), 5, "another model is asked first");
}

#[tokio::test]
async fn chat_completions_dialect_tool_loop_and_buckets() {
    // 1. OpenAI: never reasoning_content; gpt-6-sol sends Off as "none"; gpt-5 and gpt-5-mini refuse it
    let oai = ChatCompletionsProvider::with_transport(
        openai_chat_test_config(),
        FakeTransport::new([in_chunks(recorded("chat_completions_openai.sse"), 6)]),
    );
    let mut oai_sol_req = base_prepared_request("openai", "gpt-6-sol");
    oai_sol_req.thinking = ThinkingLevel::Off;
    let oai_off = oai.prepare(oai_sol_req.clone()).unwrap();
    oai_sol_req.thinking = ThinkingLevel::Max;
    assert_eq!(oai.prepare(oai_sol_req).unwrap().payload["reasoning_effort"], "max");
    assert_eq!(oai_off.payload["reasoning_effort"], "none");
    let oai_msgs = oai_off.payload["messages"].as_array().unwrap();
    assert!(oai_msgs.iter().all(|m| m.get("reasoning_content").is_none()));

    let mut oai_req = base_prepared_request("openai", "gpt-5");
    oai_req.thinking = ThinkingLevel::Off;
    assert!(matches!(oai.prepare(oai_req.clone()), Err(ProviderError::CapabilityUnsupported { .. })));

    oai_req.thinking = ThinkingLevel::High;
    let oai_high = oai.prepare(oai_req).unwrap();
    assert_eq!(oai_high.payload["reasoning_effort"], "high");
    let oai_events: Vec<ModelEvent> =
        collect_model_events(oai.start(oai_high, CancellationToken::new()).await.unwrap())
            .await
            .into_iter()
            .map(Result::unwrap)
            .collect();
    let oai_usage = oai_events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!oai_usage.cache_write_known);
    assert_eq!(oai_usage.quota_bucket_id, Some(QuotaBucketId::new("openai:api")));

    // 2. DeepSeek: the bucket is deepseek:api, deepseek:free_daily only for the listed models;
    //    deepseek-reasoner refuses Off; reasoning_content only goes back in an active tool loop
    assert_eq!(ChatCompletionsConfig::deepseek().default_quota_bucket_id, QuotaBucketId::new("deepseek:api"));
    assert_eq!(
        resolve_quota_bucket(
            &ProviderId::new("deepseek"),
            "deepseek-chat",
            None,
            Some(&QuotaBucketId::new("deepseek:api"))
        )
        .as_str(),
        "deepseek:api"
    );
    assert_eq!(
        resolve_quota_bucket(
            &ProviderId::new("deepseek"),
            "my-free-flash-clone",
            None,
            Some(&QuotaBucketId::new("deepseek:api"))
        )
        .as_str(),
        "deepseek:api"
    );
    assert_eq!(
        resolve_quota_bucket(&ProviderId::new("deepseek"), "ds4.1f", None, Some(&QuotaBucketId::new("deepseek:api")))
            .as_str(),
        "deepseek:free_daily"
    );

    let ds = ChatCompletionsProvider::with_transport(
        deepseek_chat_test_config(),
        FakeTransport::new([in_chunks(recorded("chat_completions_deepseek.sse"), 4)]),
    );
    let mut ds_reasoner_off = base_prepared_request("deepseek", "deepseek-reasoner");
    ds_reasoner_off.thinking = ThinkingLevel::Off;
    assert!(matches!(ds.build_payload(&ds_reasoner_off), Err(ProviderError::CapabilityUnsupported { .. })));

    let mut ds_req = base_prepared_request("deepseek", "ds4.1f");
    ds_req.messages.push(sample_message(
        "m4_ds",
        4,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "loop reasoning".into(), signature: None },
            Block::ToolUse { call_id: CallId::new("ds_c1"), name: "grep".into(), input: json!({}), rationale: None },
        ],
        true,
        false,
    ));
    ds_req.messages.push(sample_message(
        "m5_ds",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("ds_c1"),
            content: "ok".into(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        true,
        false,
    ));
    assert!(!ds.capabilities().can_strip_thinking_mid_tool_loop);
    let mut preserve_config = deepseek_chat_test_config();
    preserve_config.strip_historical_thinking = false;
    let preserve = ChatCompletionsProvider::new(preserve_config);
    assert!(!preserve.capabilities().can_strip_thinking_mid_tool_loop);
    assert_eq!(preserve.build_payload(&ds_req).unwrap()["messages"][4]["reasoning_content"], "loop reasoning");

    let ds_wire = ds.prepare(ds_req).unwrap();
    let ds_msgs = ds_wire.payload["messages"].as_array().unwrap();
    assert_eq!(ds_msgs[4]["reasoning_content"], "loop reasoning");
    assert!(ds_msgs.iter().enumerate().all(|(i, msg)| i == 4 || msg.get("reasoning_content").is_none()));
    assert_eq!(ds_msgs[4]["tool_calls"][0]["id"], "ds_c1");
    assert_eq!(ds_msgs[5]["tool_call_id"], "ds_c1");

    let ds_events: Vec<ModelEvent> = collect_model_events(ds.start(ds_wire, CancellationToken::new()).await.unwrap())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let ds_usage = ds_events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(ds_usage.quota_bucket_id, Some(QuotaBucketId::new("deepseek:free_daily")));
    assert!(!ds_usage.cache_write_known);
}

#[test]
fn chat_completions_max_tokens_field_by_dialect() {
    let oai = ChatCompletionsProvider::new(openai_chat_test_config());
    let oai_req = base_prepared_request("openai", "gpt-5");
    let p_oai = oai.build_payload(&oai_req).unwrap();
    assert_eq!(p_oai["max_completion_tokens"], 32_000);
    assert!(p_oai.get("max_tokens").is_none());

    let ds = ChatCompletionsProvider::new(deepseek_chat_test_config());
    let ds_req = base_prepared_request("deepseek", "deepseek-chat");
    let p_ds = ds.build_payload(&ds_req).unwrap();
    assert_eq!(p_ds["max_tokens"], 32_000);
    assert!(p_ds.get("max_completion_tokens").is_none());
}

#[test]
fn deepseek_effort_metadata_and_compatible_wire_protocols() {
    use ThinkingLevel::{High, Low, Max, Medium, Off};
    let caps = harness_providers::catalog::extract_api_model_capabilities(&json!([{
        "id":"deepseek-flash", "effort":{"supported_levels":["low","high","max"],"default_level":"high"}
    }]));
    assert_eq!(caps["deepseek-flash"].supported_thinking_levels, Some(vec![Off, Low, High, Max]));
    assert_eq!(caps["deepseek-flash"].default_thinking, Some(High));
    let table = CapabilityTable::default();
    assert_eq!(
        table.get("deepseek", "deepseek-flash").unwrap().supported_thinking_levels,
        vec![Off, Low, Medium, High, Max]
    );
    let anthropic = AnthropicProvider::new(anthropic_test_config());
    let responses = ResponsesProvider::new(responses_test_config());
    for level in [Off, Low, Medium, High, Max] {
        let mut request = base_prepared_request("ds", "deepseek-flash");
        request.thinking = level;
        let messages = anthropic.build_payload(&request).unwrap();
        let payload = responses.build_payload(&request).unwrap();
        assert_eq!(payload["model"], "deepseek-flash");
        assert!(payload.get("include").is_none());
        if level == Off {
            assert_eq!(messages["thinking"]["type"], "disabled");
            assert_eq!(payload["reasoning"]["effort"], "none");
        } else {
            assert_eq!(messages["thinking"]["type"], "adaptive");
            assert_eq!(messages["output_config"]["effort"], json!(level));
            assert_eq!(payload["reasoning"]["effort"], json!(level));
        }
    }
}
