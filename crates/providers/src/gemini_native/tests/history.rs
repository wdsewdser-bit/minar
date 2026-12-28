//! Gemini contents built from native and foreign history.

use super::*;

#[test]
fn route_switch_off_to_on_converts_pre_switch_history_to_text_while_preserving_gateway_turns() {
    // Before the switch: not native Gemini, with a foreign signature and old tool calls
    let pre_user =
        sample_message("u_pre", 1, Role::User, vec![Block::Text { text: "Read config first".to_owned() }], Vec::new());
    let pre_assistant = sample_message(
        "a_pre",
        2,
        Role::Assistant,
        vec![
            Block::Reasoning {
                text: "Anthropic internal thought".to_owned(),
                signature: Some("anthropic_foreign_sig_do_not_send".to_owned()),
            },
            Block::ToolUse {
                call_id: CallId::new("legacy_call_1"),
                name: "read_file".to_owned(),
                input: json!({ "path": "Cargo.toml" }),
                rationale: None,
            },
        ],
        // native_items of another backend
        vec![NativeItem {
            backend: "anthropic".to_owned(),
            kind: "thinking".to_owned(),
            payload: json!({ "signature": "anthropic_foreign_sig_do_not_send" }),
        }],
    );
    let pre_tool_res = sample_message(
        "t_pre",
        3,
        Role::Tool,
        vec![Block::ToolResult {
            images: Vec::new(),
            call_id: CallId::new("legacy_call_1"),
            content: "[workspace]".to_owned(),
            is_error: false,
            artifact_ref: None,
        }],
        Vec::new(),
    );

    // Turns made through agy_gateway: functionCall, thoughtSignature and functionResponse are replayed unchanged
    let gw_user =
        sample_message("u_gw", 4, Role::User, vec![Block::Text { text: "Now run probe".to_owned() }], Vec::new());
    let gw_part_thought = json!({
        "text": "Gemini native thought",
        "thought": true,
        "thoughtSignature": "gemini_sig_t1"
    });
    let gw_part_fc = json!({
        "functionCall": {
            "id": "gw_fc_1",
            "name": "probe",
            "args": { "value": 7 }
        },
        "thoughtSignature": "gemini_sig_fc1"
    });
    let gw_assistant = sample_message(
        "a_gw",
        5,
        Role::Assistant,
        vec![
            Block::Reasoning { text: "Gemini native thought".to_owned(), signature: None },
            Block::ToolUse {
                call_id: CallId::new("gw_fc_1"),
                name: "probe".to_owned(),
                input: json!({ "value": 7 }),
                rationale: None,
            },
        ],
        vec![
            NativeItem {
                backend: GEMINI_NATIVE_BACKEND.to_owned(),
                kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                payload: gw_part_thought.clone(),
            },
            NativeItem {
                backend: GEMINI_NATIVE_BACKEND.to_owned(),
                kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                payload: gw_part_fc.clone(),
            },
        ],
    );
    let gw_tool_res = sample_message(
        "t_gw",
        6,
        Role::Tool,
        vec![Block::ToolResult {
            images: Vec::new(),
            call_id: CallId::new("gw_fc_1"),
            content: "{\"ok\":true}".to_owned(),
            is_error: false,
            artifact_ref: None,
        }],
        Vec::new(),
    );

    let req = sample_prepared(
        "gemini-4-hydrogen",
        ThinkingLevel::Low,
        vec![pre_user, pre_assistant, pre_tool_res, gw_user, gw_assistant, gw_tool_res],
        json!([]),
    );
    let payload = build_gemini_native_payload(&req, &GeminiNativeConfig::agy_gateway()).unwrap();
    let contents = payload["contents"].as_array().unwrap();

    // contents[0]: u_pre ("user")
    // contents[1]: a_pre ("model") has only a text part: no functionCall, no thought, no foreign signature
    let pre_model_parts = contents[1]["parts"].as_array().unwrap();
    let serialized_pre_model = serde_json::to_string(pre_model_parts).unwrap();
    assert!(!serialized_pre_model.contains("functionCall"));
    assert!(!serialized_pre_model.contains("thoughtSignature"));
    assert!(!serialized_pre_model.contains("anthropic_foreign_sig_do_not_send"));
    assert!(pre_model_parts.iter().all(|p| p.get("thought").is_none()));
    assert!(serialized_pre_model.contains("[earlier tool call read_file("));

    // contents[2]: t_pre and u_gw are one "user" content, t_pre as text instead of a functionResponse
    let merged_user_parts = contents[2]["parts"].as_array().unwrap();
    assert!(merged_user_parts[0].get("functionResponse").is_none());
    assert!(merged_user_parts[0]["text"]
        .as_str()
        .unwrap()
        .contains("[earlier tool result read_file (ok): [workspace]]"));
    assert_eq!(merged_user_parts[1]["text"], "Now run probe");

    // contents[3] and contents[4]: what the gateway made is replayed unchanged
    assert_eq!(contents[3]["role"], "model");
    assert_eq!(contents[3]["parts"], json!([gw_part_thought, gw_part_fc]));
    assert_eq!(contents[4]["role"], "user");
    assert_eq!(
        contents[4]["parts"][0],
        json!({
            "functionResponse": {
                "id": "gw_fc_1",
                "name": "probe",
                "response": { "ok": true }
            }
        })
    );
}

#[test]
fn synthetic_cancellation_keeps_earlier_gemini_native_parts() {
    let native_part = json!({ "text": "signed thought", "thought": true, "thoughtSignature": "opaque" });
    let native = sample_message(
        "native",
        1,
        Role::Assistant,
        vec![],
        vec![NativeItem {
            backend: GEMINI_NATIVE_BACKEND.into(),
            kind: GEMINI_CONTENT_PART_KIND.into(),
            payload: native_part.clone(),
        }],
    );
    let user = sample_message("cancel-user", 2, Role::User, vec![Block::Text { text: "cancel me".into() }], vec![]);
    for text in ["(The last turn was cancelled and is not finished.)", "part of the reply"] {
        let mut closing =
            sample_message("cancel-assistant", 3, Role::Assistant, vec![Block::Text { text: text.into() }], vec![]);
        closing.source = Provenance::CoreSynthetic;
        closing.complete = false;
        let (_, contents, stats) = convert_gemini_messages(
            &[],
            &[native.clone(), user.clone(), closing],
            None,
            ForeignItemLimits::for_window(None),
        )
        .unwrap();
        assert_eq!(stats, HistoryConversionStats::default());
        assert_eq!(contents[0]["parts"], json!([native_part]));
        assert_eq!(contents[2]["parts"], json!([{ "text": text }]));
    }
}

#[tokio::test]
async fn idless_function_calls_get_unique_local_ids_without_wire_id_and_orphan_responses_become_text() {
    let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"probe\",\"args\":{\"n\":1}},\"thoughtSignature\":\"sig_no_id\"}]},\"finishReason\":\"STOP\"}]}\n\n";

    let collect_once = || async {
        let stream: crate::stream::ByteChunkStream =
            Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(sse))])));
        let mut ms = sse_bytes_to_model_stream_with_idle_timeout(
            stream,
            GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        let mut call_id = None;
        let mut native = Vec::new();
        while let Some(ev) = next_event(&mut ms).await {
            match ev.unwrap() {
                ModelEvent::ToolCall { call_id: cid, .. } => call_id = Some(cid),
                ModelEvent::NativeItemCaptured { item } => native.push(item),
                _ => {}
            }
        }
        (call_id.expect("tool call"), native)
    };

    let (cid1, native1) = collect_once().await;
    let (cid2, _native2) = collect_once().await;
    assert!(cid1.as_str().starts_with("gemini_call_"));
    assert!(cid2.as_str().starts_with("gemini_call_"));
    assert_ne!(cid1, cid2, "synthetic call IDs across separate streams must never collide");

    // Replay a part without an id, its result, and a tool result without a functionCall
    let orphan_tool = sample_message(
        "t_orphan",
        1,
        Role::Tool,
        vec![Block::ToolResult {
            images: Vec::new(),
            call_id: CallId::new("missing_call_999"),
            content: "stale result".to_owned(),
            is_error: false,
            artifact_ref: None,
        }],
        Vec::new(),
    );
    let user_msg = sample_message("u1", 2, Role::User, vec![Block::Text { text: "go".to_owned() }], Vec::new());
    let assistant_no_id = sample_message(
        "a1",
        3,
        Role::Assistant,
        vec![Block::ToolUse {
            call_id: cid1.clone(),
            name: "probe".to_owned(),
            input: json!({ "n": 1 }),
            rationale: None,
        }],
        native1,
    );
    let paired_tool = sample_message(
        "t1",
        4,
        Role::Tool,
        vec![Block::ToolResult {
            images: Vec::new(),
            call_id: cid1,
            content: "{\"val\":1}".to_owned(),
            is_error: false,
            artifact_ref: None,
        }],
        Vec::new(),
    );

    let req = sample_prepared(
        "gemini-4-hydrogen",
        ThinkingLevel::Low,
        vec![orphan_tool, user_msg, assistant_no_id, paired_tool],
        json!([]),
    );
    let payload = build_gemini_native_payload(&req, &GeminiNativeConfig::agy_gateway()).unwrap();
    let contents = payload["contents"].as_array().unwrap();

    // 1) The result without a call becomes text, never a functionResponse without a partner
    assert!(contents[0]["parts"][0].get("functionResponse").is_none());
    assert!(contents[0]["parts"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[earlier tool result missing_call_999 (ok): stale result]"));

    // 2) The part has no id: neither the replayed functionCall nor its functionResponse gets one
    let replayed_fc = &contents[1]["parts"][0]["functionCall"];
    assert!(replayed_fc.get("id").is_none(), "{replayed_fc:?}");
    assert_eq!(replayed_fc["name"], "probe");

    let replayed_fr = &contents[2]["parts"][0]["functionResponse"];
    assert!(replayed_fr.get("id").is_none(), "{replayed_fr:?}");
    assert_eq!(replayed_fr["name"], "probe");
    assert_eq!(replayed_fr["response"], json!({ "val": 1 }));
}

#[tokio::test]
async fn the_pieces_of_an_answer_are_kept_as_one_part_of_each_kind() {
    let sse = concat!(
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Think A \",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Think B\",\"thought\":true,\"thoughtSignature\":\"sig_t\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"world!\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"index\":0,\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[]}}]}\n\n"
        );
    let stream: crate::stream::ByteChunkStream = Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(sse))])));
    let mut model_stream = sse_bytes_to_model_stream_with_idle_timeout(
        stream,
        GeminiNativeStreamDecoder::new(QuotaBucketId::new("agy:gemini")),
        CancellationToken::new(),
        Duration::from_secs(5),
    );
    let mut captured = Vec::new();
    while let Some(ev) = next_event(&mut model_stream).await {
        if let ModelEvent::NativeItemCaptured { item } = ev.unwrap() {
            if item.kind == GEMINI_CONTENT_PART_KIND {
                captured.push(item.payload);
            }
        }
    }
    assert_eq!(
        captured,
        vec![
            json!({ "text": "Think A Think B", "thought": true, "thoughtSignature": "sig_t" }),
            json!({ "text": "Hello world!" }),
        ]
    );
}

/// A signature belongs to exactly the part it came with.
#[test]
fn only_parts_of_the_same_kind_are_joined() {
    let text = |text: &str| json!({ "text": text });
    let thought = |text: &str| json!({ "text": text, "thought": true });
    let with = |mut part: Value, key: &str| {
        part[key] = json!("s");
        part
    };
    let signed = |part| with(part, "thoughtSignature");
    let call = || json!({ "functionCall": { "name": "f" } });
    for (first, second, joined) in [
        (text("a"), text("b"), Some(text("ab"))),
        (thought("a"), thought("b"), Some(thought("ab"))),
        (thought("a"), signed(thought("b")), Some(signed(thought("ab")))),
        (text("a"), signed(text("b")), None),
        (signed(text("a")), text("b"), None),
        (signed(thought("a")), thought("b"), None),
        (text("a"), thought("b"), None),
        (thought("a"), text("b"), None),
        (signed(text("a")), thought("b"), None),
        (thought("a"), with(thought("b"), "new"), None),
        (text("a"), call(), None),
        (call(), call(), None),
    ] {
        let mut parts = vec![first.clone()];
        crate::gemini_native::history::push_coalesced_part(&mut parts, second.clone());
        assert_eq!(parts, joined.map_or(vec![first, second], |part| vec![part]));
    }
}

#[tokio::test]
async fn an_answer_that_repeats_the_key_is_cut_off() {
    struct EchoKeyTransport;
    impl HttpTransport for EchoKeyTransport {
        fn post_sse(
            &self,
            _req: HttpRequestSpec,
            _cancel: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            let body = "data: {\"candidates\":[{\"index\":0,\"finishReason\":\"STOP\",\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"leaked super-secret-gemini-key\"}]}}]}\n\n";
            Box::pin(async move {
                Ok(HttpSseResponse {
                    status: 200,
                    stream: Box::pin(VecChunkStream(VecDeque::from(vec![Ok(Bytes::from(body))]))),
                })
            })
        }
    }
    let mut cfg = GeminiNativeConfig::agy_gateway();
    cfg.api_key = Some("super-secret-gemini-key".to_owned());
    let provider = GeminiNativeProvider::with_transport(cfg, Arc::new(EchoKeyTransport));
    let req = sample_prepared(
        "gemini-4-hydrogen",
        ThinkingLevel::Low,
        vec![sample_message("u", 1, Role::User, vec![Block::Text { text: "hi".into() }], vec![])],
        json!([]),
    );
    let wire = provider.prepare(req).unwrap();
    let mut st = provider.start(wire, CancellationToken::new()).await.unwrap();
    let first = next_event(&mut st).await.expect("error event");
    assert!(matches!(first, Err(ProviderError::Protocol { message }) if message.contains("echoed a credential")));
}

#[test]
fn function_response_turn_stays_isolated_from_user_notes_and_nests_tool_images() {
    struct StubImageResolver;
    impl ImageResolver for StubImageResolver {
        fn resolve(&self, _blob: &harness_types::BlobRef) -> Result<Vec<u8>, ProviderError> {
            Ok(vec![1, 2, 3])
        }
    }
    let u1 = sample_message("u1", 1, Role::User, vec![Block::Text { text: "inspect".into() }], vec![]);
    let a1 = sample_message(
        "a1",
        2,
        Role::Assistant,
        vec![
            Block::ToolUse {
                call_id: CallId::new("fc_1"),
                name: "run_code".into(),
                input: json!({"code": "1"}),
                rationale: None,
            },
            Block::ToolUse {
                call_id: CallId::new("fc_2"),
                name: "run_code".into(),
                input: json!({"code": "2"}),
                rationale: None,
            },
        ],
        vec![
            NativeItem {
                backend: GEMINI_NATIVE_BACKEND.to_owned(),
                kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                payload: json!({
                    "functionCall": { "id": "fc_1", "name": "run_code", "args": {"code": "1"} },
                    "thoughtSignature": "sig_1"
                }),
            },
            NativeItem {
                backend: GEMINI_NATIVE_BACKEND.to_owned(),
                kind: GEMINI_CONTENT_PART_KIND.to_owned(),
                payload: json!({
                    "functionCall": { "id": "fc_2", "name": "run_code", "args": {"code": "2"} },
                    "thoughtSignature": "sig_2"
                }),
            },
        ],
    );
    let t1 = sample_message(
        "t1",
        3,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("fc_1"),
            content: r#"{"ok":true}"#.into(),
            is_error: false,
            images: vec![harness_types::ToolImage {
                blob: harness_types::BlobRef {
                    blake3: "deadbeef".into(),
                    rev_short: "deadbeef".into(),
                    bytes: 3,
                    media_type: "image/png".into(),
                },
                path: "shot.png".into(),
                width: 1,
                height: 1,
                drawn: None,
            }],
            artifact_ref: None,
        }],
        vec![],
    );
    let t2 = sample_message(
        "t2",
        4,
        Role::Tool,
        vec![Block::ToolResult {
            call_id: CallId::new("fc_2"),
            content: r#"{"ok":true}"#.into(),
            is_error: false,
            images: vec![],
            artifact_ref: None,
        }],
        vec![],
    );
    let note = sample_message(
        "n1",
        5,
        Role::User,
        vec![Block::HarnessNote { source: "history".into(), text: "run_code [#68896]".into() }],
        vec![],
    );
    let queued = sample_message("u2", 6, Role::User, vec![Block::Text { text: "also check tests".into() }], vec![]);

    let req = sample_prepared("gemini-4-neon", ThinkingLevel::High, vec![u1, a1, t1, t2, note, queued], json!([]));
    let payload = build_payload(&req, &GeminiNativeConfig::agy_gateway(), Some(&StubImageResolver), None).unwrap();
    let contents = payload["contents"].as_array().unwrap();
    // [0] u1 (user), [1] a1 (model), [2] t1+t2 (pure functionResponse user), [3] note+queued (plain user)
    assert_eq!(contents.len(), 4, "contents: {contents:?}");
    assert_eq!(contents[2]["role"], "user");
    let fr_parts = contents[2]["parts"].as_array().unwrap();
    assert_eq!(fr_parts.len(), 2, "two parallel tool responses must merge into one pure functionResponse turn");
    assert!(
        fr_parts.iter().all(|p| p.get("functionResponse").is_some()),
        "no non-functionResponse parts allowed: {fr_parts:?}"
    );
    assert_eq!(
        fr_parts[0]["functionResponse"]["parts"],
        json!([{ "inlineData": { "mimeType": "image/png", "data": "AQID" } }])
    );
    assert_eq!(contents[3]["role"], "user");
    let user_parts = contents[3]["parts"].as_array().unwrap();
    assert_eq!(user_parts.len(), 2, "adjacent harness note + queued user text merge into separate user turn");
    assert!(user_parts[0]["text"].as_str().unwrap().contains("run_code [#68896]"));
    assert_eq!(user_parts[1]["text"], "also check tests");
}

#[test]
fn a_larger_window_keeps_more_of_what_another_backend_did() {
    let long = "x".repeat(50_000);
    let call_id = CallId::new("foreign_call");
    let call = Block::ToolUse {
        call_id: call_id.clone(),
        name: "read_file".into(),
        input: json!({ "path": long }),
        rationale: None,
    };
    let result =
        Block::ToolResult { images: Vec::new(), call_id, content: long.clone(), is_error: false, artifact_ref: None };
    let reasoning = Block::Reasoning { text: long, signature: None };
    let request = sample_prepared(
        "gemini-4-hydrogen-low",
        ThinkingLevel::Low,
        vec![
            sample_message("a", 1, Role::Assistant, vec![reasoning, call], Vec::new()),
            sample_message("t", 2, Role::Tool, vec![result], Vec::new()),
        ],
        json!([]),
    );
    let provider = GeminiNativeProvider::new(GeminiNativeConfig::agy_gateway());
    // Characters of the reasoning, the arguments (nine of them are {"path":") and the result.
    for (window, expected) in
        [(64_000, [600, 591, 2_000]), (256_000, [1_536, 1_527, 5_120]), (1_000_000, [6_000, 5_991, 20_000])]
    {
        let mut table = crate::CapabilityTable::default();
        table.apply_wire_context_window("agy", "gemini-4-hydrogen-low", window);
        let payload = provider.prepare_with_capability_table(request.clone(), &table).unwrap().payload;
        let kept: Vec<usize> = payload["contents"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|content| content["parts"].as_array().unwrap())
            .map(|part| part["text"].as_str().unwrap().matches('x').count())
            .collect();
        assert_eq!(kept, expected, "window of {window} tokens");
    }
}
