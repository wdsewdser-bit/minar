//! The Messages API of Anthropic.

use harness_providers::anthropic::ANTHROPIC_CONTEXT_MANAGEMENT_BETA;
use harness_providers::{
    AnthropicConfig, AnthropicProvider, AnthropicStreamDecoder, RequestProvider, SseEventDecoder, SseParser,
};
use harness_types::{Block, CallId, ModelEvent, NativeItem, PreparedRequest, QuotaBucketId, Role, ThinkingLevel};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::builders::{anthropic_test_config, base_prepared_request, sample_message};
use crate::support::fake_transport::{answer, refusal, FakeTransport};
use crate::support::recorded_streams::{collect_model_events, in_chunks, recorded};
use crate::support::scripted_api::{header, ScriptedApi};

#[tokio::test]
async fn anthropic_recorded_stream_parses_thinking_native_item_tool_and_usage() {
    let raw = recorded("anthropic_stream.sse");
    let transport = FakeTransport::new([in_chunks(raw, 5)]);
    let provider = AnthropicProvider::with_transport(anthropic_test_config(), transport.clone());

    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let wire = provider.prepare(req).expect("prepare succeeds");
    let stream = provider.start(wire, CancellationToken::new()).await.expect("stream starts");
    let events: Vec<ModelEvent> =
        collect_model_events(stream).await.into_iter().map(|r| r.expect("no stream error")).collect();

    assert_eq!(events.first(), Some(&ModelEvent::ContextSnapshot { input_tokens: 2260 }));
    assert!(events.contains(&ModelEvent::ReasoningDelta { text: "先检查边界条件，再调用工具。".to_owned() }));
    assert!(events.contains(&ModelEvent::NativeItemCaptured {
        item: NativeItem {
            backend: "anthropic".to_owned(),
            kind: "thinking".to_owned(),
            payload: json!({
                "type": "thinking",
                "thinking": "先检查边界条件，再调用工具。",
                "signature": "sig_sanitized_001",
            }),
        }
    }));
    assert!(events.contains(&ModelEvent::TextDelta { text: "中文测试 🚀 café".to_owned() }));
    assert!(events.contains(&ModelEvent::ToolCall {
        call_id: CallId::new("toolu_01"),
        name: "run_code".to_owned(),
        input: json!({ "code": "console.log(42)" }),
    }));

    let usage = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event emitted");
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.cache_read_tokens, 1800);
    assert_eq!(usage.cache_write_tokens, 340);
    assert!(usage.cache_write_known);
    assert_eq!(usage.output_tokens, 92);
    assert_eq!(usage.quota_bucket_id, Some(QuotaBucketId::new("anthropic:api")));

    assert!(matches!(
        events.last(),
        Some(ModelEvent::Finished {
            finish_reason,
            native_finish_reason: Some(native),
        }) if finish_reason == "tool_calls" && native == "tool_use"
    ));
}

/// `thinking` and `output_config` of a request to a Claude model at a level.
fn claude_thinking(model: &str, level: ThinkingLevel) -> (Value, Value) {
    let mut req = base_prepared_request("anthropic", model);
    req.thinking = level;
    let payload = AnthropicProvider::new(anthropic_test_config()).build_payload(&req).unwrap();
    (payload["thinking"].clone(), payload["output_config"].clone())
}

#[tokio::test]
async fn the_models_of_5_6_are_asked_for_titles_and_for_summaries_once_they_refused() {
    const BETAS: &str = "thinking-display-titles-2026-12-01,thinking-token-count-2026-05-13";
    let refused = r#"{"error":{"type":"invalid_request_error","message":"This beta is not available here."}}"#;
    let recorded = || in_chunks(recorded("anthropic_stream.sse"), 64);
    let transport = FakeTransport::new([recorded(), refusal(400, refused), recorded(), recorded(), recorded()]);
    let config = AnthropicConfig { strip_historical_thinking: false, ..anthropic_test_config() };
    let provider = AnthropicProvider::with_transport(config, transport.clone());
    for model in ["claude-sonnet-5-6", "claude-opus-5-6", "claude-opus-5-6", "claude-opus-5-5"] {
        let mut request = base_prepared_request("anthropic", model);
        request.thinking = ThinkingLevel::High;
        let wire = provider.prepare(request).unwrap();
        let stream = provider.start(wire, CancellationToken::new()).await.unwrap();
        assert!(collect_model_events(stream).await.iter().all(Result::is_ok), "{model}");
    }

    let sent = transport.requests();
    let asked = sent.iter().map(|request| {
        let body = request.body.json();
        let betas = request.headers.iter().find(|(name, _)| name == "anthropic-beta").map(|(_, betas)| betas.as_str());
        (body["model"].as_str().unwrap().to_owned(), body["thinking"]["display"].as_str().unwrap().to_owned(), betas)
    });
    let expected = [
        ("claude-sonnet-5-6", "titles", Some(BETAS)),
        ("claude-opus-5-6", "titles", Some(BETAS)),
        ("claude-opus-5-6", "summarized", None),
        // The next request to this model does not ask again.
        ("claude-opus-5-6", "summarized", None),
        ("claude-opus-5-5", "summarized", None),
    ];
    assert!(asked.eq(expected.map(|(model, display, betas)| (model.to_owned(), display.to_owned(), betas))));
}

#[tokio::test]
async fn titles_and_a_growing_count_show_how_a_thought_goes_on() {
    let thought = |title: &str, tokens: Value| {
        let delta = json!({"type": "thinking_delta", "thinking": title, "estimated_tokens": tokens});
        json!({"type": "content_block_delta", "index": 0, "delta": delta})
    };
    let signed = json!({"type": "signature_delta", "signature": "sig"});
    let stream = [
        json!({"type": "message_start", "message": {"id": "msg_1", "usage": {"input_tokens": 4, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        thought("", json!(150)),
        thought("Reading the login code.\n", json!(50)),
        thought("", Value::Null),
        thought("", json!(25)),
        json!({"type": "content_block_delta", "index": 0, "delta": signed}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 230}}),
        json!({"type": "message_stop"}),
    ];
    let transport = FakeTransport::new([answer(stream.map(|event| format!("data: {event}\n\n")))]);
    let provider = AnthropicProvider::with_transport(anthropic_test_config(), transport);
    let wire = provider.prepare(base_prepared_request("anthropic", "claude-opus-5-6")).unwrap();
    let stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let events: Vec<ModelEvent> = collect_model_events(stream).await.into_iter().map(Result::unwrap).collect();

    let progress = |estimated_tokens: u64| ModelEvent::ThinkingProgress { estimated_tokens };
    let title = ModelEvent::ReasoningDelta { text: "Reading the login code.\n".to_owned() };
    let shown =
        |event: &&ModelEvent| matches!(event, ModelEvent::ReasoningDelta { .. } | ModelEvent::ThinkingProgress { .. });
    let shown: Vec<&ModelEvent> = events.iter().filter(shown).collect();
    assert_eq!(shown, [&progress(150), &title, &progress(200), &progress(225)]);
    // The block goes back to the API as it came.
    let block = json!({"type": "thinking", "thinking": "Reading the login code.\n", "signature": "sig"});
    assert!(events.iter().any(|event| {
        matches!(event, ModelEvent::NativeItemCaptured { item } if item.kind == "thinking" && item.payload == block)
    }));
}

#[test]
fn a_claude_model_thinks_at_the_closest_level_it_has_and_shows_a_summary() {
    use ThinkingLevel::{High, Low, Max, Medium, Off, Persistent, XHigh};
    let at = |effort: &str| (json!({"type": "adaptive", "display": "summarized"}), json!({"effort": effort}));

    for (level, effort) in [(Low, "low"), (Medium, "medium"), (High, "high"), (XHigh, "xhigh"), (Max, "max")] {
        assert_eq!(claude_thinking("claude-opus-5-5", level), at(effort));
    }
    // Only ChatGPT has a level above Max.
    assert_eq!(claude_thinking("claude-opus-5-5", Persistent), at("max"));
    // This one has max but not xhigh.
    assert_eq!(claude_thinking("claude-opus-4-6", XHigh), at("max"));
    for model in ["claude-sonnet-5-5", "claude-haiku-5-5"] {
        for level in [High, XHigh, Max] {
            assert_eq!(claude_thinking(model, level), at("high"), "{model}");
        }
    }

    // How a model stops thinking, and what the ones do that cannot.
    assert_eq!(claude_thinking("claude-sonnet-5-5", Off), (json!({"type": "between_tools"}), Value::Null));
    assert_eq!(claude_thinking("claude-haiku-5-5", Off), (json!({"type": "disabled"}), Value::Null));
    assert_eq!(claude_thinking("claude-opus-5-5", Off), at("low"));
    assert_eq!(claude_thinking("claude-fable-5-2", Off), at("low"));
}

#[test]
fn anthropic_turn_and_tool_loop_thinking_retention_and_clear_thinking() {
    let mut req = base_prepared_request("anthropic", "claude-fable-5-2");
    // A tool loop after the active user message m3 (m4 complete=true, m5 tool_result)
    req.messages.push(sample_message(
        "m4",
        4,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "active tool loop thought".to_owned(), signature: Some("sig_active".to_owned()) },
            Block::ToolUse {
                call_id: CallId::new("c1"),
                name: "read".to_owned(),
                input: json!({"path": "Cargo.toml"}),
                rationale: None,
            },
        ],
        true,
        false,
    ));
    req.messages.push(sample_message(
        "m5",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("c1"),
            content: "ok".to_owned(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        true,
        false,
    ));

    // Default: nothing is cleared or stripped
    let provider = AnthropicProvider::new(anthropic_test_config());
    let p_default = provider.build_payload(&req).unwrap();
    assert!(p_default.get("context_management").is_none());
    assert!(p_default["messages"][1]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["type"] == "thinking" && b["signature"] == "sig_hist"));
    assert!(!provider.capabilities().can_strip_thinking_in_window);

    // clear_thinking_20251015 on the server: the history is not rewritten here
    let mut cfg_server = anthropic_test_config();
    cfg_server.strip_historical_thinking = true;
    cfg_server.emit_clear_thinking_edit = true;
    let p_server = AnthropicProvider::new(cfg_server).build_payload(&req).unwrap();
    assert_eq!(p_server["context_management"]["edits"][0]["type"], "clear_thinking_20251015");
    let m2_blocks = p_server["messages"][1]["content"].as_array().unwrap();
    assert!(m2_blocks.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_hist"));
    let m4_blocks = p_server["messages"][3]["content"].as_array().unwrap();
    assert!(m4_blocks.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_active"));

    // No edit on the server, but stripping: only m2 before active_turn_start loses its thinking, the active loop m4
    // keeps it
    let mut cfg_client = anthropic_test_config();
    cfg_client.strip_historical_thinking = true;
    cfg_client.emit_clear_thinking_edit = false;
    let p_client = AnthropicProvider::new(cfg_client).build_payload(&req).unwrap();
    assert!(p_client.get("context_management").is_none());
    let m2_stripped = p_client["messages"][1]["content"].as_array().unwrap();
    assert!(!m2_stripped.iter().any(|b| b["type"] == "thinking"));
    let m4_kept = p_client["messages"][3]["content"].as_array().unwrap();
    assert!(m4_kept.iter().any(|b| b["type"] == "thinking" && b["signature"] == "sig_active"));
}

#[test]
fn anthropic_redacted_thinking_replay_and_no_unsigned_forgery() {
    let mut decoder = AnthropicStreamDecoder::new(QuotaBucketId::new("anthropic:api"));
    let mut events = Vec::new();
    let sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque_blob_xyz\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let mut parser = SseParser::new();
    for ev in parser.push_bytes(sse.as_bytes()).unwrap() {
        events.extend(decoder.on_sse_event(ev).unwrap());
    }
    let captured = events
        .iter()
        .find_map(|e| match e {
            ModelEvent::NativeItemCaptured { item } => Some(item.clone()),
            _ => None,
        })
        .expect("redacted_thinking captured");
    assert_eq!(captured.backend, "anthropic");
    assert_eq!(captured.kind, "redacted_thinking");
    assert_eq!(captured.payload["data"], "opaque_blob_xyz");

    // redacted_thinking is replayed unchanged, a Block::Reasoning without a signature never becomes a thinking block
    let mut cfg = anthropic_test_config();
    cfg.strip_historical_thinking = false;
    let provider = AnthropicProvider::new(cfg);
    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    let mut asst_redacted = sample_message(
        "m_red",
        2,
        Role::Assistant,
        vec![Block::Text { text: "after redacted".to_owned() }],
        true,
        false,
    );
    asst_redacted.native_items.push(captured);
    let asst_unsigned = sample_message(
        "m_unsigned",
        3,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "unsigned thought must not be forged".to_owned(), signature: None },
            Block::Text { text: "plain text".to_owned() },
        ],
        true,
        false,
    );
    req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "q1".into() }], true, false),
        asst_redacted,
        asst_unsigned,
        sample_message("u2", 4, Role::User, vec![Block::Text { text: "q2".into() }], false, false),
    ];
    let payload = provider.build_payload(&req).unwrap();
    let m1_blocks = payload["messages"][1]["content"].as_array().unwrap();
    assert_eq!(m1_blocks[0]["type"], "redacted_thinking");
    assert_eq!(m1_blocks[0]["data"], "opaque_blob_xyz");
    let m2_blocks = payload["messages"][2]["content"].as_array().unwrap();
    assert!(!m2_blocks.iter().any(|b| b["type"] == "thinking"), "unsigned thinking must never be forged");
}

/// The beta header that goes over the wire with a request.
async fn sent_beta_header(config: AnthropicConfig, request: &PreparedRequest) -> Option<String> {
    let transport = FakeTransport::new([in_chunks(recorded("anthropic_stream.sse"), 64)]);
    let provider = AnthropicProvider::with_transport(config, transport.clone());
    let wire = provider.prepare(request.clone()).unwrap();
    let _stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let sent = transport.requests();
    sent[0].headers.iter().find(|(name, _)| name == "anthropic-beta").map(|(_, value)| value.clone())
}

#[tokio::test]
async fn anthropic_context_management_auto_injects_and_dedups_beta_header() {
    let mut cfg = anthropic_test_config();
    cfg.strip_historical_thinking = true;
    cfg.beta_headers = vec![
        "interleaved-thinking-2025-05-14".to_owned(),
        format!("  {} , interleaved-thinking-2025-05-14 ", ANTHROPIC_CONTEXT_MANAGEMENT_BETA),
    ];
    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let payload = AnthropicProvider::new(cfg.clone()).build_payload(&req).unwrap();
    assert!(payload.get("context_management").is_some());
    let beta_val = sent_beta_header(cfg, &req).await.expect("anthropic-beta header present");
    let parts: Vec<&str> = beta_val.split(',').collect();
    assert_eq!(parts, vec!["interleaved-thinking-2025-05-14", ANTHROPIC_CONTEXT_MANAGEMENT_BETA]);

    // No beta header without context_management and beta_headers
    let mut cfg_off = anthropic_test_config();
    cfg_off.emit_clear_thinking_edit = false;
    let payload_off = AnthropicProvider::new(cfg_off.clone()).build_payload(&req).unwrap();
    assert!(payload_off.get("context_management").is_none());
    assert_eq!(sent_beta_header(cfg_off, &req).await, None);
}

#[test]
fn anthropic_cache_breakpoints_never_placed_on_thinking_blocks() {
    let mut cfg = anthropic_test_config();
    cfg.strip_historical_thinking = false;
    let provider = AnthropicProvider::new(cfg);
    let mut req = base_prepared_request("anthropic", "claude-opus-5-5");
    req.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "first user".into() }], true, false),
        sample_message(
            "a1",
            2,
            Role::Assistant,
            vec![Block::Reasoning { text: "thought only".into(), signature: Some("sig_only".into()) }],
            true,
            false,
        ),
        sample_message("u2", 3, Role::User, vec![Block::Text { text: "second user".into() }], false, false),
    ];
    let payload = provider.build_payload(&req).unwrap();
    assert!(count_cache_breakpoints(&payload) <= 4);
    for msg in payload["messages"].as_array().unwrap() {
        for block in msg["content"].as_array().unwrap() {
            let ty = block["type"].as_str().unwrap_or("");
            if ty == "thinking" || ty == "redacted_thinking" {
                assert!(block.get("cache_control").is_none(), "cache_control must never sit on {ty}");
            }
        }
    }
}

#[test]
fn anthropic_tail_breakpoint_lets_each_step_read_the_previous_one() {
    let provider = AnthropicProvider::new(anthropic_test_config());

    // Round 1: [U1, A1, U2]
    let mut r1 = base_prepared_request("anthropic", "claude-sonnet-5-5");
    r1.messages = vec![
        sample_message("u1", 1, Role::User, vec![Block::Text { text: "turn1 user".into() }], true, false),
        sample_message("a1", 2, Role::Assistant, vec![Block::Text { text: "turn1 reply".into() }], true, false),
        sample_message("u2", 3, Role::User, vec![Block::Text { text: "turn2 user".into() }], true, false),
    ];
    let p1 = provider.build_payload(&r1).unwrap();
    assert!(count_cache_breakpoints(&p1) <= 4);
    assert!(p1["tools"].as_array().unwrap().last().unwrap().get("cache_control").is_some());
    assert!(p1["system"][0].get("cache_control").is_some());
    assert!(p1["system"].as_array().unwrap().last().unwrap().get("cache_control").is_some());
    assert!(p1["messages"][2]["content"][0].get("cache_control").is_some(), "the last breakpoint follows the tail");
    assert!(p1["messages"][0]["content"][0].get("cache_control").is_none());

    // Round 2: a tool step more [A2 (tool_use), T2 (tool_result)]
    let mut r2 = r1.clone();
    r2.messages.push(sample_message(
        "a2",
        4,
        Role::Assistant,
        vec![Block::ToolUse {
            call_id: CallId::new("call_a6"),
            name: "run_code".into(),
            input: json!({"code": "1+1"}),
            rationale: None,
        }],
        true,
        false,
    ));
    r2.messages.push(sample_message(
        "t2",
        5,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("call_a6"),
            content: "2".into(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        true,
        false,
    ));
    let p2 = provider.build_payload(&r2).unwrap();
    assert!(count_cache_breakpoints(&p2) <= 4);

    assert!(p2["messages"][4]["content"][0].get("cache_control").is_some(), "a tool result carries it inside the loop");

    // What one step wrote to the cache must be the same bytes in the next one (the breakpoints do not count).
    let without_markers = |payload: &Value| {
        let mut payload = payload.clone();
        for key in ["tools", "system"] {
            for block in payload[key].as_array_mut().unwrap() {
                block.as_object_mut().unwrap().remove("cache_control");
            }
        }
        for message in payload["messages"].as_array_mut().unwrap() {
            for block in message["content"].as_array_mut().unwrap() {
                block.as_object_mut().unwrap().remove("cache_control");
            }
        }
        payload
    };
    let (c1, c2) = (without_markers(&p1), without_markers(&p2));
    assert_eq!((&c1["tools"], &c1["system"]), (&c2["tools"], &c2["system"]));
    assert_eq!(c1["messages"].as_array().unwrap()[..], c2["messages"].as_array().unwrap()[..3]);

    // After one more user message U3 the last breakpoint still follows the end
    let mut r3 = r1;
    r3.messages.push(sample_message(
        "a2",
        4,
        Role::Assistant,
        vec![Block::Text { text: "reply2".into() }],
        true,
        false,
    ));
    r3.messages.push(sample_message(
        "u3",
        5,
        Role::User,
        vec![Block::Text { text: "turn3 user".into() }],
        false,
        false,
    ));
    let p3 = provider.build_payload(&r3).unwrap();
    assert!(count_cache_breakpoints(&p3) <= 4);
    assert!(p3["messages"][2]["content"][0].get("cache_control").is_none());
    assert!(p3["messages"][4]["content"][0].get("cache_control").is_some());
}

/// How many `cache_control` breakpoints an Anthropic request has.
fn count_cache_breakpoints(payload: &Value) -> usize {
    let mut count = 0usize;
    for key in ["tools", "system"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            count += arr.iter().filter(|v| v.get("cache_control").is_some()).count();
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                count += blocks.iter().filter(|b| b.get("cache_control").is_some()).count();
            }
        }
    }
    count
}

#[test]
fn anthropic_cache_control_ttl_1h_vs_default_5m() {
    // Default 300 s (5m): cache_control has no ttl
    let prov_5m = AnthropicProvider::new(anthropic_test_config());
    let req = base_prepared_request("anthropic", "claude-opus-5-5");
    let p_5m = prov_5m.build_payload(&req).unwrap();
    assert_eq!(prov_5m.capabilities().cache_ttl_secs, 300);
    assert_eq!(p_5m["tools"].as_array().unwrap().last().unwrap()["cache_control"], json!({"type": "ephemeral"}));
    assert_eq!(p_5m["system"][0]["cache_control"], json!({"type": "ephemeral"}));

    // 3600 s (1h): every breakpoint has "ttl": "1h"
    let mut cfg_1h = anthropic_test_config();
    cfg_1h.cache_ttl_secs = 3600;
    let prov_1h = AnthropicProvider::new(cfg_1h);
    assert_eq!(prov_1h.capabilities().cache_ttl_secs, 3600);
    let p_1h = prov_1h.build_payload(&req).unwrap();
    let expected_1h = json!({"type": "ephemeral", "ttl": "1h"});
    assert_eq!(p_1h["tools"].as_array().unwrap().last().unwrap()["cache_control"], expected_1h);
    assert_eq!(p_1h["system"][0]["cache_control"], expected_1h);
    let tail = p_1h["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().last().unwrap();
    assert_eq!(tail["cache_control"], expected_1h);
}

#[tokio::test]
async fn anthropic_compatible_directory_falls_back_without_changing_messages_url() {
    use harness_providers::catalog::{assemble_with_key, inspect_with_key, ProviderConfig};
    let models =
        r#"{"object":"list","data":[{"id":"deepseek-flash","context_window":1048576,"max_output_tokens":393216}]}"#;
    let api = ScriptedApi::new([
        ("404 Not Found", String::new()),
        ("404 Not Found", String::new()),
        ("200 OK", models.into()),
        ("200 OK", String::from_utf8(recorded("anthropic_stream.sse")).unwrap()),
    ])
    .await;
    let p = ProviderConfig {
        id: "anthropic".into(),
        kind: "anthropic".into(),
        base_url: format!("{}/anthropic/", api.url),
        api_key_env: String::new(),
        models: vec![],
        ..Default::default()
    };
    let state =
        inspect_with_key(&p, &harness_types::SystemClock, false, Default::default(), Some("sk-fixture".into())).await;
    assert_eq!(state["models"], json!(["deepseek-flash"]));
    let cap = &state["model_capabilities"]["deepseek-flash"];
    assert_eq!(cap["context_window"], 1_048_576);
    assert_eq!(cap["max_output_tokens"], 393_216);
    assert_eq!(state["conversation_status"], "unverified");
    assert!(!state.to_string().contains("sk-fixture"));
    let provider = assemble_with_key(&p, "sk-fixture".into()).unwrap();
    let wire = provider.prepare(base_prepared_request("anthropic", state["models"][0].as_str().unwrap())).unwrap();
    let stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let events = collect_model_events(stream).await;
    assert!(events.iter().any(|e| matches!(e, Ok(ModelEvent::Finished { .. }))));
    let requests = api.requests().await;
    let paths = ["GET /anthropic/v1/models", "GET /v1/models", "GET /models", "POST /anthropic/v1/messages"];
    for (i, (request, path)) in requests.iter().zip(paths).enumerate() {
        assert!(request.starts_with(&format!("{path} ")), "{request}");
        assert_eq!(header(request, "x-api-key").as_deref(), Some("sk-fixture"));
        assert_eq!(header(request, "authorization").is_some_and(|v| v == "Bearer sk-fixture"), matches!(i, 1 | 2));
    }
    let sent: Value = serde_json::from_str(requests[3].split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(sent["model"], "deepseek-flash");
}

#[tokio::test]
async fn anthropic_discovery_and_messages_share_normalized_endpoints() {
    use harness_providers::catalog::{models_url, ProviderConfig};

    for (base, version_root) in [
        ("https://example.test", "https://example.test/v1"),
        ("https://example.test/v1", "https://example.test/v1"),
        ("https://example.test/v1/", "https://example.test/v1"),
        ("https://example.test/proxy/", "https://example.test/proxy/v1"),
        ("https://example.test/proxy/v1/", "https://example.test/proxy/v1"),
        ("https://example.test/proxy/v1/messages/", "https://example.test/proxy/v1"),
        ("https://example.test/proxy/v1/models", "https://example.test/proxy/v1"),
    ] {
        let catalog = ProviderConfig {
            id: "anthropic".into(),
            kind: "anthropic".into(),
            base_url: base.into(),
            api_key_env: String::new(),
            models: vec![],
            ..Default::default()
        };
        assert_eq!(models_url(&catalog), format!("{version_root}/models"), "{base}");
        let mut config = anthropic_test_config();
        config.base_url = base.into();
        let transport = FakeTransport::new([in_chunks(vec![], 1)]);
        let anthropic = AnthropicProvider::with_transport(config, transport.clone());
        let wire = anthropic.prepare(base_prepared_request("anthropic", "claude-sonnet-5-5")).unwrap();
        let _ = anthropic.start(wire, CancellationToken::new()).await.unwrap();
        assert_eq!(transport.requests()[0].url, format!("{version_root}/messages"), "{base}");
    }
}
