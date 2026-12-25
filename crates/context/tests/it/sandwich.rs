//! The layers of a request and their bytes.

use std::collections::BTreeMap;

use harness_context::{
    assemble_sandwich_with_prefix_and_patch, AssembledContext, SandwichInput, DEFAULT_IMAGE_TTL_TURNS,
};
use harness_types::backend::RequestCapabilities;
use harness_types::features::{ContextLimits, FeaturePreset, HarnessFeatures, HarnessFeaturesPatch};
use harness_types::ids::{CallId, MessageId};
use harness_types::message::{BlobRef, Block, Message, PrefetchedSlice, Provenance, Role};
use harness_types::tiers::Tier;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::support::{
    assemble_sandwich, assert_blobs_hash_the_request, make_assistant_msg, make_user_msg, small_input,
    without_historical_thinking,
};

const FIXTURE_SANDWICH: &str = include_str!("../fixtures/sandwich_features_cases.json");

#[derive(Deserialize)]
struct SandwichFixtureFile {
    cases: Vec<SandwichFixtureCase>,
}

#[derive(Deserialize)]
struct SandwichFixtureCase {
    name: String,
    preset: FeaturePreset,
    patch: HarnessFeaturesPatch,
    backend: String,
    expected_system_layer_count: usize,
    expected_layer1_contains: Vec<String>,
    expected_layer1_excludes: Vec<String>,
    expect_thinking_present: bool,
    expect_prefetch_present: bool,
    expect_squash_present: bool,
    expect_claude_overhead: u64,
    expect_meets_min_cache: bool,
}

#[test]
fn rationale_is_optional_and_old_thinking_is_left_out() {
    let on = HarnessFeatures { enable_rationale: true, ..HarnessFeatures::ultra_saver() };
    let off = HarnessFeatures { enable_rationale: false, ..HarnessFeatures::ultra_saver() };

    for features in [&on, &off] {
        let schema = harness_types::tool_schema::tool_surface_for_features(features);
        let params = &schema["tools"][0]["parameters"];
        assert_eq!(params["properties"]["rationale"]["type"], "string");
        assert!(params["properties"]["rationale"]["minLength"].is_null());
        assert!(!params["required"].as_array().unwrap().iter().any(|field| field == "rationale"));
    }

    let mut msgs = vec![make_assistant_msg(
        2,
        vec![
            Block::Reasoning { text: "deep thinking".to_string(), signature: Some("sig_1".to_string()) },
            Block::Text { text: "final answer".to_string() },
        ],
        true,
    )];

    // With rationales, a native API request leaves out the thinking of finished turns.
    let native = RequestCapabilities::native_api(300);
    assert_eq!(without_historical_thinking(&msgs, &on, &native), msgs);
    msgs.push(make_user_msg(3, vec![Block::Text { text: "next turn".into() }]));
    let stripped = without_historical_thinking(&msgs, &on, &native);
    assert!(!stripped[0].blocks.iter().any(|b| matches!(b, Block::Reasoning { .. })));

    // Without rationales, thinking stays.
    let preserved_off = without_historical_thinking(&msgs, &off, &native);
    assert!(preserved_off[0].blocks.iter().any(|b| matches!(b, Block::Reasoning { .. })));

    // A subscription bridge cannot strip it inside a window.
    let claude = RequestCapabilities::claude_subscription();
    let preserved_bridge = without_historical_thinking(&msgs, &on, &claude);
    assert!(preserved_bridge[0].blocks.iter().any(|b| matches!(b, Block::Reasoning { .. })));
}

#[test]
fn thinking_strip_preserves_two_completed_tool_steps_in_the_active_turn() {
    let user = |seq| make_user_msg(seq, vec![Block::Text { text: format!("user {seq}") }]);
    let assistant = |seq| {
        make_assistant_msg(
            seq,
            vec![
                Block::Reasoning { text: format!("thinking {seq}"), signature: Some(format!("sig {seq}")) },
                Block::ToolUse {
                    call_id: CallId::new(format!("call-{seq}")),
                    name: "run_code".into(),
                    input: json!({}),
                    rationale: Some(format!("tool rationale {seq}")),
                },
            ],
            true,
        )
    };
    let result = |seq| {
        make_user_msg(
            seq,
            vec![Block::ToolResult {
                call_id: CallId::new(format!("call-{}", seq - 1)),
                content: "ok".into(),
                is_error: false,
                images: Vec::new(),
                artifact_ref: None,
            }],
        )
    };
    let mut msgs = vec![user(1), assistant(2), result(3), user(4), assistant(5), result(6), assistant(7), result(8)];
    for idx in [1, 4, 6] {
        msgs[idx].canonical_bytes_ref = Some(BlobRef::from_bytes(b"signed assistant bytes", "application/json"));
    }
    let features = HarnessFeatures { enable_rationale: true, ..HarnessFeatures::default() };
    let stripped = without_historical_thinking(&msgs, &features, &RequestCapabilities::native_api(300));
    assert_eq!(stripped.len(), msgs.len());
    assert_eq!(stripped[1].blocks, msgs[1].blocks[1..]); // Historical rationale survives.
    assert_eq!(stripped[3..], msgs[3..]); // Both signed thinking blocks and rationales survive.

    let mut mid_loop = RequestCapabilities::native_api(300);
    mid_loop.can_strip_thinking_mid_tool_loop = true;
    let stripped = without_historical_thinking(&msgs, &features, &mid_loop);
    assert_eq!(stripped.len(), msgs.len());
    for idx in [1, 4, 6] {
        assert_eq!(stripped[idx].blocks, msgs[idx].blocks[1..]); // Rationale is part of ToolUse.
        assert!(stripped[idx].canonical_bytes_ref.is_none());
        assert_eq!(stripped[idx + 1], msgs[idx + 1]); // Tool result is unmodified.
    }
}

#[test]
fn each_feature_set_gives_the_same_bytes_every_time() {
    let fixture: SandwichFixtureFile = serde_json::from_str(FIXTURE_SANDWICH).expect("parse sandwich fixture");

    let mut tier_models = BTreeMap::new();
    tier_models.insert(Tier::Low, vec!["ds4.1-flash".to_string()]);
    tier_models.insert(Tier::Med, vec!["agy/4h".to_string()]);
    tier_models.insert(Tier::High, vec!["claude/opus".to_string()]);
    tier_models.insert(Tier::XHigh, vec!["claude/fable".to_string()]);

    let base_messages = vec![
        make_user_msg(1, vec![Block::Text { text: "请定位上下文拼装 bug".to_string() }]),
        make_assistant_msg(
            2,
            vec![
                Block::Reasoning { text: "内部长思考...".to_string(), signature: Some("sig".to_string()) },
                Block::SystemSquash { summary: "已完成微事务 [#1~#2]".to_string(), squashed_through_seq: 2 },
                Block::Text { text: "已修复并验证。".to_string() },
            ],
            true,
        ),
        make_user_msg(3, vec![Block::Text { text: "继续检查工具循环".into() }]),
    ];

    let slices = vec![PrefetchedSlice {
        path: "crates/context/src/sandwich.rs".to_string(),
        start_line: 1,
        end_line: 20,
        rev_short: "deadbeef".to_string(),
        verbatim_lines: "1: // header".to_string(),
        reason: "core assembler".to_string(),
    }];

    for case in fixture.cases {
        let mut features = HarnessFeatures::from_preset(case.preset);
        features.apply_patch(&case.patch);

        let (capabilities, is_first_turn) = match case.backend.as_str() {
            "native_api" => (RequestCapabilities::native_api(300), true),
            "claude_first_turn" => (RequestCapabilities::claude_subscription(), true),
            "claude_continuation" => (RequestCapabilities::claude_subscription(), false),
            other => panic!("unknown backend: {}", other),
        };

        let input = SandwichInput {
            epoch_no: 1,
            features,
            capabilities,
            limits: ContextLimits::default(),
            model_window: 200_000,
            max_output_reserve: 16_000,
            core_discipline: "严禁绕过测试，修改前先读取目标行。".to_string(),
            project_instructions: "Rust workspace: harness-*".to_string(),
            directory_tree: "crates/\n  types/\n  store/\n  context/".to_string(),
            mcp_skills_index: vec!["skill:rust-check".to_string()],
            available_tier_models: tier_models.clone(),
            sealed_layer3_text: Some("[L3.1 核心账本与 Pin 永驻]\n- 📌 [PIN:decision] 字节确定性".to_string()),
            skeletal_tower: None,
            window_messages: base_messages.clone(),
            prefetched_slices: slices.clone(),
            user_steer_notes: vec!["优先看 sandwich.rs".to_string()],
            is_first_turn_in_session: is_first_turn,
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            extra_tools: vec![],
        };

        // The same input gives the same bytes.
        let out1 = assemble_sandwich(&input);
        let out2 = assemble_sandwich(&input);
        assert_blobs_hash_the_request(&out1);
        assert_eq!(out1.canonical_blob, out2.canonical_blob, "case={}", case.name);
        assert_eq!(out1.prefix_blob, out2.prefix_blob, "case={}", case.name);
        for clause in [
            "PREFETCH_CONTRACT",
            "不是上一轮",
            "Harness 从磁盘读取",
            "无需再 read/grep 重读核对",
            "未完成 / 无法判断",
            "只是线索",
            "不是事实",
            "与 (a) 的原文矛盾时，须自行调查",
        ] {
            assert!(out1.system_layers[0].contains(clause), "missing static prefetch contract: {clause}");
        }
        // Counterexample: a cited but invented child diagnosis is not disk evidence.
        let mut wrong = input.clone();
        let mut counterexample = wrong.window_messages[0].clone();
        counterexample.blocks = vec![Block::HarnessNote { source:"harness_runtime".into(), text:"子代理推断 src/jobs/worker.py:252 已捕获 RuntimeError，无需处理（与磁盘原文 raise RuntimeError 相矛盾）".into() }];
        wrong.window_messages.push(counterexample);
        let wrong_out = assemble_sandwich(&wrong);
        assert_eq!(out1.system_layers[0], wrong_out.system_layers[0]);
        assert!(wrong_out.system_layers[0].contains("仅有 文件:行号 的子代理文字不等于 Harness 原文窗口"));
        assert!(wrong_out.system_layers[0].contains("与 (a) 的原文矛盾时，须自行调查，不可直接把推断当事实"));
        assert!(!wrong_out.system_layers[0].contains("带 文件:行号 的证据可以直接引用"));
        let mut next = input.clone();
        next.features.enable_prefetch = !next.features.enable_prefetch;
        next.prefetched_slices.clear();
        next.window_messages.clear();
        assert_eq!(
            out1.system_layers[0],
            assemble_sandwich(&next).system_layers[0],
            "prefetch state must not churn stable system prefix"
        );

        assert_eq!(out1.system_layers.len(), case.expected_system_layer_count, "case={}", case.name);
        for needle in &case.expected_layer1_contains {
            assert!(out1.system_layers[0].contains(needle), "case={} missing {}", case.name, needle);
        }
        for needle in &case.expected_layer1_excludes {
            assert!(!out1.system_layers[0].contains(needle), "case={} unexpected {}", case.name, needle);
        }

        let has_thinking = out1.messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::Reasoning { .. })));
        assert_eq!(has_thinking, case.expect_thinking_present, "case={}", case.name);

        let has_prefetch =
            out1.messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::PrefetchedContext { .. })));
        assert_eq!(has_prefetch, case.expect_prefetch_present, "case={}", case.name);

        let has_squash = out1.messages.iter().any(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. })));
        assert_eq!(has_squash, case.expect_squash_present, "case={}", case.name);

        assert_eq!(
            out1.budget.bridge_overhead.counted_overhead_tokens, case.expect_claude_overhead,
            "case={}",
            case.name
        );
        assert_eq!(
            out1.budget.bridge_overhead.meets_min_cacheable_prefix, case.expect_meets_min_cache,
            "case={}",
            case.name
        );
    }

    // A new turn in the same epoch changes layer 4 only.
    let mut input_t1 = SandwichInput {
        epoch_no: 2,
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        limits: ContextLimits::default(),
        model_window: 200_000,
        max_output_reserve: 16_000,
        core_discipline: "core".to_string(),
        project_instructions: "inst".to_string(),
        directory_tree: "crates/".to_string(),
        mcp_skills_index: vec![],
        available_tier_models: tier_models,
        sealed_layer3_text: Some("sealed layer3".to_string()),
        skeletal_tower: None,
        window_messages: vec![make_user_msg(1, vec![Block::Text { text: "turn 1".to_string() }])],
        prefetched_slices: vec![],
        user_steer_notes: vec![],
        is_first_turn_in_session: true,
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        extra_tools: vec![],
    };
    let turn1 = assemble_sandwich(&input_t1);
    input_t1.window_messages.push(make_user_msg(3, vec![Block::Text { text: "turn 2".to_string() }]));
    input_t1.is_first_turn_in_session = false;
    let turn2 = assemble_sandwich(&input_t1);
    assert_eq!(turn1.prefix_blob, turn2.prefix_blob);
    assert_ne!(turn1.canonical_blob, turn2.canonical_blob);
}

/// A hot switch hands the last request of a running turn to the other release as JSON, in either direction.
#[test]
fn an_assembled_request_can_move_between_this_release_and_older_ones() {
    let assembled = assemble_sandwich(&small_input(RequestCapabilities::native_api(300)));
    let mut stored = serde_json::to_value(&assembled).unwrap();
    assert_eq!(stored["canonical_bytes"], json!([]), "an older release refuses the state without this field");

    stored["canonical_bytes"] = json!([123, 125]); // what an older release writes
    assert_eq!(serde_json::from_value::<AssembledContext>(stored).unwrap(), assembled);
}

#[test]
fn retained_prefix_refreshes_the_budget_for_final_system_and_selected_tools() {
    use harness_context::sandwich::estimate_tool_schema_tokens;
    let mut caps = RequestCapabilities::claude_subscription();
    caps.min_cacheable_prefix_tokens = Some(1024);
    let layer4 = assemble_sandwich(&small_input(caps.clone())).budget.layer4_tokens;
    let assemble_with = |layers: &[String], schema: &Value| {
        let input = small_input(caps.clone());
        assemble_sandwich_with_prefix_and_patch(input, Some(layers.to_vec()), Some(schema.clone()), |_| {})
    };
    let layers = vec!["字".repeat(9_000), "rules".into(), "tower".into(), "extra".into()];
    let schema = json!({"mode":"retained","tools":[{"name":"lookup","description":"工".repeat(1100)}]});
    let system: u64 = layers.iter().map(|s| harness_context::estimate_tokens(s)).sum();
    let assembled = assemble_with(&layers, &schema);
    let overhead = assembled.budget.bridge_overhead.counted_overhead_tokens;
    assert_eq!(assembled.budget.layer1_tokens, 9_000 + overhead);
    assert_eq!(assembled.budget.additional_system_tokens, 2);
    assert!(assembled.budget.bridge_overhead.meets_min_cacheable_prefix);
    assert!(!assembled.budget.layer1_within_cap);
    assert_eq!(assembled.budget.tool_schema_tokens, estimate_tool_schema_tokens(&schema));
    assert_eq!(assembled.budget.total_tokens, system + overhead + layer4 + estimate_tool_schema_tokens(&schema));
    assert_eq!(assembled.system_layers, layers);
    assert_eq!(assembled.tools_schema, schema);
    assert_blobs_hash_the_request(&assembled);

    let assembled = assemble_with(&["OK".into()], &json!({"tools":[]}));
    assert!(!assembled.budget.bridge_overhead.meets_min_cacheable_prefix);
    assert!(assembled.budget.layer1_within_cap);
    assert_eq!(assembled.budget.tool_schema_tokens, 0);
    assert_eq!(assembled.budget.total_tokens, 1 + overhead + layer4);
}

#[test]
fn line_endings_do_not_change_the_request() {
    // CRLF and LF input give the same bytes and hashes.
    let mut tier_models = BTreeMap::new();
    tier_models.insert(Tier::Low, vec!["ds4.1-flash".to_string(), "ds4.1-flash".to_string()]);

    let make_input = |nl: &str| SandwichInput {
        epoch_no: 1,
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        limits: ContextLimits::default(),
        model_window: 200_000,
        max_output_reserve: 16_000,
        core_discipline: format!("line1{}line2", nl),
        project_instructions: format!("rule1{}rule2", nl),
        directory_tree: format!("crates/{}  context/", nl),
        mcp_skills_index: vec![],
        available_tier_models: tier_models.clone(),
        sealed_layer3_text: Some(format!("l3_a{}l3_b", nl)),
        skeletal_tower: None,
        window_messages: vec![make_user_msg(1, vec![Block::Text { text: format!("hello{}world", nl) }])],
        prefetched_slices: vec![PrefetchedSlice {
            path: "a.rs".to_string(),
            start_line: 1,
            end_line: 2,
            rev_short: "abcd1234".to_string(),
            verbatim_lines: format!("1: fn a() {{}}{}2: // end", nl),
            reason: "ctx".to_string(),
        }],
        user_steer_notes: vec![format!("steer1{}steer2", nl)],
        is_first_turn_in_session: true,
        image_ttl_turns: 3,
        extra_tools: vec![],
    };
    let out_lf = assemble_sandwich(&make_input("\n"));
    let out_crlf = assemble_sandwich(&make_input("\r\n"));
    assert_blobs_hash_the_request(&out_crlf);
    assert_eq!(out_lf.canonical_blob, out_crlf.canonical_blob);
    assert_eq!(out_lf.prefix_blob, out_crlf.prefix_blob);
}

/// A message whose blocks were all stripped goes, and a stale canonical_bytes_ref with it.
#[test]
fn layer_4_leaves_sealed_messages_alone_and_drops_empty_ones() {
    let mut user_1 = make_user_msg(1, vec![Block::Text { text: "初始问题".to_string() }]);
    let blob_1 = BlobRef::from_bytes(b"sealed-user-1", "application/json");
    user_1.canonical_bytes_ref = Some(blob_1.clone());
    let squash_only_msg = Message {
        id: MessageId("sq_2".to_string()),
        seq: 2,
        role: Role::System,
        blocks: vec![Block::SystemSquash { summary: "sq".to_string(), squashed_through_seq: 2 }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: Some(BlobRef::from_bytes(b"sq", "application/json")),
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    let tool_3 = Message {
        id: MessageId("tool_3".to_string()),
        seq: 3,
        role: Role::Tool,
        blocks: vec![Block::ToolResult {
            call_id: CallId("c1".to_string()),
            content: "ok".to_string(),
            is_error: false,
            images: Vec::new(),
            artifact_ref: None,
        }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    let features_no_squash = HarnessFeatures { enable_rewind_squash: false, ..HarnessFeatures::ultra_saver() };
    let out_layer4 = assemble_sandwich(&SandwichInput {
        epoch_no: 1,
        features: features_no_squash,
        capabilities: RequestCapabilities::native_api(300),
        limits: ContextLimits::default(),
        model_window: 200_000,
        max_output_reserve: 16_000,
        core_discipline: "core".to_string(),
        project_instructions: "inst".to_string(),
        directory_tree: "crates/".to_string(),
        mcp_skills_index: vec![],
        available_tier_models: BTreeMap::new(),
        sealed_layer3_text: None,
        skeletal_tower: None,
        window_messages: vec![user_1, squash_only_msg, tool_3],
        prefetched_slices: vec![],
        user_steer_notes: vec!["先别改测试".to_string()],
        is_first_turn_in_session: false,
        image_ttl_turns: 3,
        extra_tools: vec![],
    });
    assert_eq!(out_layer4.messages[0].canonical_bytes_ref, Some(blob_1), "不得篡改已封口 User(#1)");
    assert_eq!(out_layer4.messages[0].blocks.len(), 1);
    assert!(out_layer4.messages.iter().all(|m| !m.blocks.is_empty()), "不得残留空 blocks 消息");
    assert_eq!(out_layer4.messages.last().unwrap().seq, 4, "末尾追加的新用户消息 seq 不得倒退为 0");
}
