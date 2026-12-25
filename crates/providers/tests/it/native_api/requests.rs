//! What every native API has in common about a request.

use harness_providers::{
    resolve_v1_endpoint, AnthropicProvider, CapabilityTable, ChatCompletionsConfig, ChatCompletionsProvider,
    RequestProvider, ResponsesConfig, ResponsesProvider,
};
use harness_types::{BlobRef, Block, CallId, ModelEvent, ProviderError, ProviderId, Role, StepId, ThinkingLevel};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::builders::{
    anthropic_test_config, base_prepared_request, deepseek_chat_test_config, openai_chat_test_config,
    responses_test_config, sample_message, MapImageResolver,
};
use crate::support::fake_transport::{Answer, FakeTransport};
use crate::support::recorded_streams::{collect_model_events, in_chunks, recorded};

// Every native API must retain system squash prefixes.
#[test]
fn system_squash_is_present_in_all_native_wire_prefixes() {
    let marker = "W17_NATIVE_SNAPSHOT_DIFF";
    let mut request = base_prepared_request("openai", "gpt-4o");
    request.thinking = ThinkingLevel::Off;
    let mut squash = request.messages[0].clone();
    squash.role = Role::System;
    squash.blocks = vec![Block::SystemSquash { summary: marker.into(), squashed_through_seq: 42 }];
    request.messages.insert(0, squash);
    let responses = ResponsesProvider::new(ResponsesConfig::default()).build_payload(&request).unwrap();
    assert!(responses["instructions"].as_str().unwrap().contains(marker));
    let chat = ChatCompletionsProvider::new(ChatCompletionsConfig::default()).build_payload(&request).unwrap();
    assert!(chat["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "system" && m["content"].as_str().is_some_and(|t| t.contains(marker))));
    request.provider_id = ProviderId::new("anthropic");
    request.model_id = "claude-haiku-4-5".into();
    let anthropic = AnthropicProvider::new(anthropic_test_config()).build_payload(&request).unwrap();
    assert!(anthropic["system"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["text"].as_str().is_some_and(|t| t.contains(marker))));
}

#[tokio::test]
async fn offline_verification_wire_preserves_verdicts_and_call_ids() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    fn frame(sse: &mut String, kind: &str, mut payload: Value) {
        payload["type"] = json!(kind);
        sse.push_str(&format!("event: {kind}\ndata: {payload}\n\n"));
    }

    fn reply(id: &str, tool_cases: &[Value], stop_reason: &str) -> Answer {
        let mut sse = String::new();
        frame(
            &mut sse,
            "message_start",
            json!({
                "message": {"id": id, "type": "message", "role": "assistant",
                    "usage": {"input_tokens": 11, "output_tokens": 0}}
            }),
        );
        for (index, case) in tool_cases.iter().enumerate() {
            frame(
                &mut sse,
                "content_block_start",
                json!({
                    "index": index,
                    "content_block": {"type":"tool_use", "id":case["id"], "name":"run_code", "input":{}}
                }),
            );
            frame(
                &mut sse,
                "content_block_delta",
                json!({
                    "index": index,
                    "delta": {"type":"input_json_delta", "partial_json":case["input"].to_string()}
                }),
            );
            frame(&mut sse, "content_block_stop", json!({"index": index}));
        }
        frame(
            &mut sse,
            "message_delta",
            json!({
                "delta": {"stop_reason":stop_reason, "stop_sequence":null},
                "usage": {"output_tokens":4}
            }),
        );
        frame(&mut sse, "message_stop", json!({}));
        in_chunks(sse.into_bytes(), 17)
    }

    let cases: Vec<Value> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../bridge/mcp/fixtures/verification-wire.json"
    )))
    .unwrap();
    let transport = FakeTransport::new([
        reply("msg_offline_actions", &cases, "tool_use"),
        reply("msg_offline_done", &[], "end_turn"),
    ]);
    let provider = AnthropicProvider::with_transport(anthropic_test_config(), transport.clone());
    let mut request = base_prepared_request("anthropic", "claude-opus-5-5");
    let mut features = HarnessFeatures::ultra_saver();
    features.targeted_verify = true;
    features.proof_carrying_patch = true;
    request.tools_schema = tool_surface_for_features(&features);
    request.messages.truncate(1);
    let stream = provider.start(provider.prepare(request.clone()).unwrap(), CancellationToken::new()).await.unwrap();
    let events = collect_model_events(stream).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        events.last(), Some(ModelEvent::Finished { finish_reason, .. }) if finish_reason == "tool_calls"
    ));
    let calls: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCall { call_id, name, input } => {
                Some(Block::ToolUse { call_id, name, input, rationale: None })
            }
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), cases.len());
    let mut results = Vec::new();
    for (call, case) in calls.iter().zip(&cases) {
        let Block::ToolUse { call_id, name, input, .. } = call else { unreachable!() };
        assert_eq!(call_id.as_str(), case["id"].as_str().unwrap());
        assert_eq!(name, "run_code");
        assert_eq!(input, &case["input"]);
        results.push(Block::ToolResult {
            call_id: call_id.clone(),
            content: case["result"].to_string(),
            is_error: case["is_error"].as_bool().unwrap(),
            artifact_ref: None,
            images: Vec::new(),
        });
    }
    // Inject tool outputs directly. Never evaluate the supplied run_code.
    request.messages.extend([
        sample_message("offline_calls", 2, Role::Assistant, calls, true, false),
        sample_message("offline_results", 3, Role::Tool, results, true, false),
    ]);
    request.step_id = StepId::new("step_02");
    let stream = provider.start(provider.prepare(request).unwrap(), CancellationToken::new()).await.unwrap();
    let events = collect_model_events(stream).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        events.last(), Some(ModelEvent::Finished { native_finish_reason: Some(reason), .. }) if reason == "end_turn"
    ));

    let seen = transport.requests();
    assert_eq!(seen.len(), 2);
    let before = seen[0].body.json();
    let after = seen[1].body.json();
    assert_eq!(before["system"], after["system"]);
    assert_eq!(before["tools"], after["tools"]);
    let description = before["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "run_code").unwrap()
        ["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("require_exact") && description.contains("proof_paths"));
    let wire_results = |payload: &Value| -> Vec<(Value, Value, Value, Value)> {
        payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|msg| {
                msg["content"].as_array().unwrap().iter().filter(|block| block["type"] == "tool_result").map(|block| {
                    (
                        msg["role"].clone(),
                        block["tool_use_id"].clone(),
                        block["is_error"].clone(),
                        block["content"].clone(),
                    )
                })
            })
            .collect()
    };
    assert!(wire_results(&before).is_empty());
    assert_eq!(
        wire_results(&after),
        cases
            .iter()
            .map(|case| (
                json!("user"),
                case["id"].clone(),
                case["is_error"].clone(),
                json!(case["result"].to_string())
            ))
            .collect::<Vec<_>>()
    );
}

#[test]
fn folded_variant_wire_payload_uses_only_the_advertised_model_id() {
    let mut table = CapabilityTable::default();
    table.register_or_fold_provider_models(
        "fixture",
        "responses",
        &["example-low".into(), "example-high".into()],
        &Default::default(),
        None,
    );
    let wire_model = table.expand_model("fixture", "responses", "example", ThinkingLevel::High);
    let mut req = base_prepared_request("fixture", &wire_model);
    req.thinking = ThinkingLevel::High;
    let responses = ResponsesProvider::new(responses_test_config());
    let payload = responses.prepare_with_capability_table(req.clone(), &table).unwrap().payload;
    assert_eq!(payload["model"], "example-high");
    assert!(payload.get("reasoning").is_none());

    let chat = ChatCompletionsProvider::new(ChatCompletionsConfig::openai());
    let payload = chat.prepare_with_capability_table(req, &table).unwrap().payload;
    assert_eq!(payload["model"], "example-high");
    assert!(payload.get("reasoning_effort").is_none());

    let mut request = base_prepared_request("workbuddy", "deepseek-v4.1-flash");
    request.thinking = ThinkingLevel::Off;
    let payload = chat.prepare_with_capability_table(request, &table).unwrap().payload;
    assert_eq!(payload["model"], "deepseek-v4.1-flash");
    assert_eq!(payload["reasoning_effort"], "none");
}

#[test]
fn image_resolver_native_blocks_and_explicit_errors() {
    let img_bytes = b"fake-png-bytes";
    let blob = BlobRef::from_bytes(img_bytes, "image/png");
    let resolver = MapImageResolver::with_blob(&blob, img_bytes);

    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    req.messages = vec![sample_message(
        "img_u1",
        1,
        Role::User,
        vec![Block::Image { blob: blob.clone(), alt_text: Some("fallback text ignored".into()) }],
        true,
        false,
    )];

    // Without an ImageResolver every API reports an error, the image never becomes text
    assert!(matches!(
        AnthropicProvider::new(anthropic_test_config()).build_payload(&req),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
    let mut req_oai = req.clone();
    req_oai.provider_id = ProviderId::new("openai");
    req_oai.model_id = "gpt-5".to_owned();
    assert!(matches!(
        ResponsesProvider::new(responses_test_config()).build_payload(&req_oai),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
    assert!(matches!(
        ChatCompletionsProvider::new(openai_chat_test_config()).build_payload(&req_oai),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));

    // With one, each API gets its own Base64 image block
    let p_ant = AnthropicProvider::new(anthropic_test_config())
        .with_image_resolver(resolver.clone())
        .build_payload(&req)
        .unwrap();
    assert_eq!(p_ant["messages"][0]["content"][0]["type"], "image");
    assert_eq!(p_ant["messages"][0]["content"][0]["source"]["type"], "base64");

    let p_rsp = ResponsesProvider::new(responses_test_config())
        .with_image_resolver(resolver.clone())
        .build_payload(&req_oai)
        .unwrap();
    assert_eq!(p_rsp["input"][0]["content"][0]["type"], "input_image");

    let p_cc = ChatCompletionsProvider::new(openai_chat_test_config())
        .with_image_resolver(resolver.clone())
        .build_payload(&req_oai)
        .unwrap();
    assert_eq!(p_cc["messages"][1]["content"][0]["type"], "image_url");

    // The DeepSeek dialect refuses images
    let mut req_ds = req;
    req_ds.provider_id = ProviderId::new("deepseek");
    req_ds.model_id = "ds4.1f".to_owned();
    assert!(matches!(
        ChatCompletionsProvider::new(deepseek_chat_test_config()).with_image_resolver(resolver).build_payload(&req_ds),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
}

#[test]
fn capability_table_models_and_channel_cache_ttl() {
    let table = CapabilityTable::default();

    for model_id in ["claude-fable-5-2", "claude-opus-5-6", "claude-sonnet-5-6", "claude-haiku-5-5"] {
        let entry = table.get("anthropic", model_id).unwrap();
        assert_eq!(entry.capabilities.cache_ttl_secs, 300);
        assert!(entry.capabilities.supports_explicit_cache_breakpoints);
        assert!(!entry.capabilities.can_strip_thinking_in_window);
        assert!(entry.capabilities.thinking_counts_in_later_input);
    }
    assert!(!table.get("anthropic", "claude-fable-5-2").unwrap().capabilities.lossless_thinking_switch);
    assert!(!table.get("anthropic", "claude-opus-5-6").unwrap().capabilities.lossless_thinking_switch);
    assert!(!table.get("anthropic", "claude-sonnet-5-6").unwrap().capabilities.lossless_thinking_switch);

    assert_eq!(table.get("deepseek", "ds4.1f").unwrap().capabilities.cache_ttl_secs, 300);
}

#[tokio::test]
async fn base_url_endpoint_joining_supports_root_v1_and_full_url() {
    assert_eq!(
        resolve_v1_endpoint("https://api.openai.com", "chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        resolve_v1_endpoint("https://api.openai.com/v1", "chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        resolve_v1_endpoint("http://127.0.0.1:8317/v1/", "chat/completions"),
        "http://127.0.0.1:8317/v1/chat/completions"
    );
    assert_eq!(
        resolve_v1_endpoint("http://127.0.0.1:8317/v1/chat/completions", "chat/completions"),
        "http://127.0.0.1:8317/v1/chat/completions"
    );

    for (base_url, expected_chat_url, expected_resp_url) in [
        ("https://api.openai.com", "https://api.openai.com/v1/chat/completions", "https://api.openai.com/v1/responses"),
        ("http://127.0.0.1:8317/v1", "http://127.0.0.1:8317/v1/chat/completions", "http://127.0.0.1:8317/v1/responses"),
        (
            "http://127.0.0.1:8317/v1/chat/completions",
            "http://127.0.0.1:8317/v1/chat/completions",
            "http://127.0.0.1:8317/v1/responses",
        ),
    ] {
        let mut chat_cfg = openai_chat_test_config();
        chat_cfg.base_url = base_url.to_owned();
        let chat_transport = FakeTransport::new([in_chunks(recorded("chat_completions_openai.sse"), 64)]);
        let chat = ChatCompletionsProvider::with_transport(chat_cfg, chat_transport.clone());
        let chat_wire = chat.prepare(base_prepared_request("openai", "gpt-5")).unwrap();
        let _ = chat.start(chat_wire, CancellationToken::new()).await.unwrap();
        assert_eq!(chat_transport.requests()[0].url, expected_chat_url);

        let mut resp_cfg = responses_test_config();
        resp_cfg.base_url = if base_url.ends_with("/chat/completions") {
            "http://127.0.0.1:8317/v1/responses".to_owned()
        } else {
            base_url.to_owned()
        };
        let resp_transport = FakeTransport::new([in_chunks(recorded("responses_stream.sse"), 64)]);
        let resp = ResponsesProvider::with_transport(resp_cfg, resp_transport.clone());
        let resp_wire = resp.prepare(base_prepared_request("openai", "gpt-6-sol")).unwrap();
        let _ = resp.start(resp_wire, CancellationToken::new()).await.unwrap();
        assert_eq!(resp_transport.requests()[0].url, expected_resp_url);
    }
}

#[test]
fn native_history_stays_the_same_after_a_soft_reject_and_a_hint() {
    let provider = AnthropicProvider::new(anthropic_test_config());
    let mut req = base_prepared_request("anthropic", "claude-sonnet-5-5");
    req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "inspect files".into() }], true, false),
        sample_message(
            "a1",
            2,
            Role::Assistant,
            vec![
                Block::Reasoning { text: "step 1".into(), signature: Some("sig-d4-1".into()) },
                Block::ToolUse {
                    call_id: CallId::new("call_soft_1"),
                    name: "run_code".into(),
                    input: json!({"code": "await h.write('x.txt', '1')"}),
                    rationale: None,
                },
            ],
            true,
            false,
        ),
        sample_message(
            "t1",
            3,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("call_soft_1"),
                content: json!({
                    "status": "behavior_soft_reject",
                    "code": "BEHAVIOR_SOFT_REJECT",
                    "rule": "high_context_stall",
                    "message": "soft reject"
                })
                .to_string(),
                is_error: false,
                images: Vec::new(),
                artifact_ref: None,
            }],
            true,
            false,
        ),
        sample_message(
            "a2",
            4,
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: CallId::new("call_hint_2"),
                name: "run_code".into(),
                input: json!({"code": "return await h.read('a.txt')"}),
                rationale: None,
            }],
            true,
            false,
        ),
        sample_message(
            "t2",
            5,
            Role::Tool,
            vec![Block::ToolResult {
                call_id: CallId::new("call_hint_2"),
                content: json!({
                    "ok": true,
                    "value": {"lines": 1},
                    "_harness_hint": {"rule": "micro_hint_only", "phase": "warned", "message": "combine reads"}
                })
                .to_string(),
                is_error: false,
                images: Vec::new(),
                artifact_ref: None,
            }],
            true,
            false,
        ),
        sample_message("a3", 6, Role::Assistant, vec![Block::Text { text: "done".into() }], true, false),
        sample_message("u2", 7, Role::User, vec![Block::Text { text: "continue".into() }], false, false),
    ];

    let p1 = provider.build_payload(&req).unwrap();
    let p2 = provider.build_payload(&req).unwrap();
    assert_eq!(p1["messages"], p2["messages"], "reloaded native history must stay identical");

    let msgs = p1["messages"].as_array().unwrap();
    let mut tool_use_ids = Vec::new();
    let mut tool_result_ids = Vec::new();
    for (idx, msg) in msgs.iter().enumerate() {
        let blocks = msg["content"].as_array().unwrap();
        let uses: Vec<&str> =
            blocks.iter().filter(|b| b["type"] == "tool_use").filter_map(|b| b["id"].as_str()).collect();
        if !uses.is_empty() {
            assert_eq!(msg["role"], "assistant");
            let next_blocks = msgs[idx + 1]["content"].as_array().unwrap();
            assert_eq!(msgs[idx + 1]["role"], "user");
            let next_results: Vec<&str> = next_blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .filter_map(|b| b["tool_use_id"].as_str())
                .collect();
            assert_eq!(uses, next_results, "tool_use/tool_result pairing broken at msg {idx}");
            tool_use_ids.extend(uses.iter().map(|s| (*s).to_owned()));
        }
        for b in blocks.iter().filter(|b| b["type"] == "tool_result") {
            tool_result_ids.push(b["tool_use_id"].as_str().unwrap().to_owned());
        }
    }
    assert_eq!(tool_use_ids, vec!["call_soft_1".to_owned(), "call_hint_2".to_owned()]);
    assert_eq!(tool_result_ids, tool_use_ids, "tool_result must not duplicate or orphan");
}

fn custom_body_set() -> harness_providers::extra_body::ExtraBody {
    harness_providers::extra_body::ExtraBody::new(
        Some(
            json!({"provider":{"order":["fireworks"],"allow_fallbacks":false},"service_tier":"flex","temperature":0.2,"model":"evil","stream":false,"messages":[],"tools":[],"stream_options":{"include_usage":false}}),
        ),
        [(
            "deepseek/deepseek-v4:floor".to_owned(),
            json!({"provider":{"allow_fallbacks":true,"sort":"price"},"service_tier":"spot"}),
        )]
        .into(),
    )
}

fn usage_debug(events: Vec<Result<ModelEvent, ProviderError>>) -> (String, usize) {
    let events: Vec<ModelEvent> = events.into_iter().map(Result::unwrap).collect();
    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(format!("{usage:?}")),
            _ => None,
        })
        .unwrap();
    (usage, events.len())
}

#[tokio::test]
async fn custom_extra_body_merges_into_chat_payload_and_stream_still_parses() {
    let model = "deepseek/deepseek-v4:floor";
    let mut cfg = openai_chat_test_config();
    cfg.extra_body = custom_body_set();
    let custom = ChatCompletionsProvider::with_transport(
        cfg,
        FakeTransport::new([in_chunks(recorded("chat_completions_openai.sse"), 6)]),
    );
    let plain = ChatCompletionsProvider::with_transport(
        openai_chat_test_config(),
        FakeTransport::new([in_chunks(recorded("chat_completions_openai.sse"), 6)]),
    );
    let mut req = base_prepared_request("openai", "gpt-5");
    req.model_id = model.to_owned();
    let wire = custom.prepare(req.clone()).unwrap();
    let p = &wire.payload;
    assert_eq!(p["provider"], json!({"order":["fireworks"],"allow_fallbacks":true,"sort":"price"}));
    assert_eq!(p["service_tier"], "spot");
    assert_eq!(p["temperature"], 0.2);
    assert_eq!(p["model"], model);
    assert_eq!(p["stream"], true);
    assert_eq!(p["stream_options"], json!({"include_usage": true}));
    assert!(p["messages"].as_array().is_some_and(|m| !m.is_empty()));
    assert_eq!(p["reasoning_effort"], "high");
    let events = collect_model_events(custom.start(wire, CancellationToken::new()).await.unwrap()).await;
    let plain_wire = plain.prepare(req).unwrap();
    assert!(plain_wire.payload.get("provider").is_none());
    let plain_events = collect_model_events(plain.start(plain_wire, CancellationToken::new()).await.unwrap()).await;
    assert_eq!(usage_debug(events), usage_debug(plain_events));
}

#[tokio::test]
async fn custom_extra_body_merges_into_responses_payload_and_stream_still_parses() {
    let mut cfg = responses_test_config();
    cfg.extra_body = custom_body_set();
    let custom =
        ResponsesProvider::with_transport(cfg, FakeTransport::new([in_chunks(recorded("responses_stream.sse"), 64)]));
    let plain = ResponsesProvider::with_transport(
        responses_test_config(),
        FakeTransport::new([in_chunks(recorded("responses_stream.sse"), 64)]),
    );
    let mut req = base_prepared_request("custom", "gpt-6.3-astra");
    let wire = custom.prepare(req.clone()).unwrap();
    let plain_wire = plain.prepare(req.clone()).unwrap();
    let p = &wire.payload;
    assert_eq!(p["provider"], json!({"order":["fireworks"],"allow_fallbacks":false}));
    assert_eq!(p["service_tier"], "flex");
    assert_eq!(p["model"], "gpt-6.3-astra");
    assert_eq!(p["stream"], true);
    assert_eq!(p["input"], plain_wire.payload["input"]);
    assert_eq!(p["tools"], plain_wire.payload["tools"]);
    // Cache key and reasoning stay harness-derived unless explicitly overridden by the user.
    assert_eq!(p["prompt_cache_key"], plain_wire.payload["prompt_cache_key"]);
    assert_eq!(p["reasoning"], plain_wire.payload["reasoning"]);
    let events = collect_model_events(custom.start(wire, CancellationToken::new()).await.unwrap()).await;
    let plain_events = collect_model_events(plain.start(plain_wire, CancellationToken::new()).await.unwrap()).await;
    assert_eq!(usage_debug(events), usage_debug(plain_events));
    req.model_id = "@preset/dsk".into();
    assert_eq!(custom.build_payload(&req).unwrap()["model"], "@preset/dsk");
}

#[test]
fn custom_extra_body_applies_to_anthropic_payload() {
    let mut cfg = anthropic_test_config();
    cfg.extra_body = custom_body_set();
    let mut req = base_prepared_request("anthropic", "claude-haiku-4-5");
    let base = AnthropicProvider::new(anthropic_test_config()).build_payload(&req).unwrap();
    let p = AnthropicProvider::new(cfg).build_payload(&req).unwrap();
    assert_eq!(p["service_tier"], "flex");
    assert_eq!(p["messages"], base["messages"]);
    assert_eq!(p["model"], "claude-haiku-4-5");
    assert_eq!(p["stream"], true);
    req.model_id = "x".into();
}
