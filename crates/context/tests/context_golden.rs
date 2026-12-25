//! W03 harness-context 黄金夹具与确定性契约测试。
//! W03 harness-context golden fixture and byte-determinism contract tests.

use std::collections::{BTreeMap, BTreeSet};

use harness_context::{
    assemble_rewind_squash, assemble_sandwich, build_skeletal_tower, dehydrate_long_code_blocks,
    effective_context_limit, evaluate_handoff, extract_notes_with_seqs, fold_expired_images, should_mark_tx_start,
    strip_historical_thinking, ChapterCard, HandoffAction, HandoffReason,
    HotFileEntry, LedgerNoteEntry, PinnedItem, PreflightGateStatus, RewindSquashInput,
    SandwichInput, SkeletalTowerInput, SquashOutcome, SquashedFileDiff, TowerBudget,
    SQUASH_EXCERPT_SIDE_CHARS, SQUASH_MAX_FILE_ENTRIES, SQUASH_SUMMARY_MAX_CHARS,
    DEFAULT_IMAGE_TTL_TURNS,
};
use harness_types::backend::{BackendCommand, RequestCapabilities};
use harness_types::events::{
    BlobRef, Block, Message, NoteTag, PrefetchedSlice, Provenance, Role,
};
use harness_types::features::{
    ContextLimits, FeaturePreset, HarnessFeatures, HarnessFeaturesPatch,
};
use harness_types::ids::{CallId, CheckpointId, DeviceId, MessageId};
use harness_types::tiers::Tier;
use serde::Deserialize;
use serde_json::json;

const FIXTURE_NOTES: &str = include_str!("fixtures/note_parser_cases.json");
const FIXTURE_SANDWICH: &str = include_str!("fixtures/sandwich_features_cases.json");
const FIXTURE_TOWER: &str = include_str!("fixtures/skeletal_tower_cases.json");
const FIXTURE_REWIND: &str = include_str!("fixtures/rewind_squash_cases.json");

#[derive(Deserialize)]
struct NoteFixtureFile {
    cases: Vec<NoteFixtureCase>,
}

#[derive(Deserialize)]
struct NoteFixtureCase {
    name: String,
    enable_inline_notes: bool,
    valid_session_seqs: Vec<u64>,
    input: String,
    expected_notes: Vec<NoteTag>,
    expected_rejection_codes: Vec<String>,
}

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

#[derive(Deserialize)]
struct TowerFixtureFile {
    handoff_cases: Vec<HandoffFixtureCase>,
    budget_scaling_cases: Vec<BudgetScalingCase>,
}

#[derive(Deserialize)]
struct HandoffFixtureCase {
    name: String,
    enable_skeletal_handoff: bool,
    backend: String,
    limit_tokens: u64,
    model_window: u64,
    max_output_reserve: u64,
    current_usage_tokens: u64,
    idle_secs: u64,
    agy_micro_window_ratio: Option<f32>,
    expected_effective_limit: u64,
    expected_action: String,
}

#[derive(Deserialize)]
struct BudgetScalingCase {
    effective_limit: u64,
    expected_total: u64,
    expected_t1: u64,
    expected_t2: u64,
    expected_t3: u64,
}

#[derive(Deserialize)]
struct RewindFixtureFile {
    cases: Vec<RewindFixtureCase>,
}

#[derive(Deserialize)]
struct RewindFixtureCase {
    name: String,
    enable_rewind_squash: bool,
    enable_silent_preflight: bool,
    backend: String,
    has_checkpoint: bool,
    has_applied_file_writes: bool,
    explicit_squash_requested: bool,
    preflight: String,
    expected_outcome: String,
    expected_rejection_code: Option<String>,
}

fn make_user_msg(seq: u64, blocks: Vec<Block>) -> Message {
    Message {
        id: MessageId(format!("msg_{}", seq)),
        seq,
        role: Role::User,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::User {
            device_id: DeviceId("dev_1".to_string()),
        },
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}

fn make_assistant_msg(seq: u64, blocks: Vec<Block>, complete: bool) -> Message {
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

#[test]
fn golden_note_parser_cases() {
    let fixture: NoteFixtureFile = serde_json::from_str(FIXTURE_NOTES).expect("parse note fixture");
    for case in fixture.cases {
        let features = HarnessFeatures {
            enable_inline_notes: case.enable_inline_notes,
            ..HarnessFeatures::ultra_saver()
        };
        let valid_seqs: BTreeSet<u64> = case.valid_session_seqs.iter().copied().collect();
        let res = extract_notes_with_seqs(&case.input, &features, &valid_seqs);
        assert_eq!(res.notes, case.expected_notes, "case={}", case.name);
        let diag_codes: Vec<String> = res
            .diagnostics
            .iter()
            .map(|d| d.code.code_name().to_string())
            .collect();
        assert_eq!(diag_codes, case.expected_rejection_codes, "case={}", case.name);

        if !case.enable_inline_notes {
            assert_eq!(res.cleaned_text, case.input, "case={}", case.name);
        }
    }
}

#[test]
fn golden_optional_rationale_schema_and_thinking_stripping() {
    let on = HarnessFeatures {
        enable_rationale: true,
        ..HarnessFeatures::ultra_saver()
    };
    let off = HarnessFeatures {
        enable_rationale: false,
        ..HarnessFeatures::ultra_saver()
    };

    for features in [&on, &off] {
        let schema = harness_types::features::tool_surface_for_features(features);
        let params = &schema["tools"][0]["parameters"];
        assert_eq!(params["properties"]["rationale"]["type"], "string");
        assert!(params["properties"]["rationale"]["minLength"].is_null());
        assert!(!params["required"].as_array().unwrap().iter().any(|field| field == "rationale"));
    }

    let mut msgs = vec![make_assistant_msg(
        2,
        vec![
            Block::Reasoning {
                text: "deep thinking".to_string(),
                signature: Some("sig_1".to_string()),
            },
            Block::Text {
                text: "final answer".to_string(),
            },
        ],
        true,
    )];

    // 原生 API + enable_rationale=true -> 剥离已封口历史 thinking
    let native = RequestCapabilities::native_api(300);
    assert_eq!(strip_historical_thinking(&msgs, &on, &native), msgs);
    msgs.push(make_user_msg(3, vec![Block::Text { text: "next turn".into() }]));
    let stripped = strip_historical_thinking(&msgs, &on, &native);
    assert!(!stripped[0]
        .blocks
        .iter()
        .any(|b| matches!(b, Block::Reasoning { .. })));

    // enable_rationale=false -> 完整保留 thinking
    let preserved_off = strip_historical_thinking(&msgs, &off, &native);
    assert!(preserved_off[0]
        .blocks
        .iter()
        .any(|b| matches!(b, Block::Reasoning { .. })));

    // 订阅桥接 can_strip_thinking_in_window=false -> 窗口内保留 thinking
    let claude = RequestCapabilities::claude_subscription();
    let preserved_bridge = strip_historical_thinking(&msgs, &on, &claude);
    assert!(preserved_bridge[0]
        .blocks
        .iter()
        .any(|b| matches!(b, Block::Reasoning { .. })));
}

#[test]
fn thinking_strip_preserves_two_completed_tool_steps_in_the_active_turn() {
    let user = |seq| make_user_msg(seq, vec![Block::Text { text: format!("user {seq}") }]);
    let assistant = |seq| make_assistant_msg(seq, vec![
        Block::Reasoning { text: format!("thinking {seq}"), signature: Some(format!("sig {seq}")) },
        Block::ToolUse {
            call_id: CallId::new(format!("call-{seq}")),
            name: "run_code".into(),
            input: json!({}),
            rationale: Some(format!("tool rationale {seq}")),
        },
    ], true);
    let result = |seq| make_user_msg(seq, vec![Block::ToolResult {
        call_id: CallId::new(format!("call-{}", seq - 1)),
        content: "ok".into(),
        is_error: false,
        images: Vec::new(),
        artifact_ref: None,
    }]);
    let mut msgs = vec![user(1), assistant(2), result(3), user(4), assistant(5), result(6), assistant(7), result(8)];
    for idx in [1, 4, 6] {
        msgs[idx].canonical_bytes_ref = Some(BlobRef::from_bytes(b"signed assistant bytes", "application/json"));
    }
    let features = HarnessFeatures { enable_rationale: true, ..HarnessFeatures::default() };
    let stripped = strip_historical_thinking(&msgs, &features, &RequestCapabilities::native_api(300));
    assert_eq!(stripped.len(), msgs.len());
    assert_eq!(stripped[1].blocks, msgs[1].blocks[1..]); // Historical rationale survives.
    assert_eq!(stripped[3..], msgs[3..]); // Both signed thinking blocks and rationales survive.

    let mut mid_loop = RequestCapabilities::native_api(300);
    mid_loop.can_strip_thinking_mid_tool_loop = true;
    let stripped = strip_historical_thinking(&msgs, &features, &mid_loop);
    assert_eq!(stripped.len(), msgs.len());
    for idx in [1, 4, 6] {
        assert_eq!(stripped[idx].blocks, msgs[idx].blocks[1..]); // Rationale is part of ToolUse.
        assert!(stripped[idx].canonical_bytes_ref.is_none());
        assert_eq!(stripped[idx + 1], msgs[idx + 1]); // Tool result is unmodified.
    }
}

#[test]
fn golden_sandwich_features_and_byte_determinism() {
    let fixture: SandwichFixtureFile =
        serde_json::from_str(FIXTURE_SANDWICH).expect("parse sandwich fixture");

    let mut tier_models = BTreeMap::new();
    tier_models.insert(Tier::Low, vec!["ds4.1-flash".to_string()]);
    tier_models.insert(Tier::Med, vec!["agy/4h".to_string()]);
    tier_models.insert(Tier::High, vec!["claude/opus".to_string()]);
    tier_models.insert(Tier::XHigh, vec!["claude/fable".to_string()]);

    let base_messages = vec![
        make_user_msg(
            1,
            vec![Block::Text {
                text: "请定位上下文拼装 bug".to_string(),
            }],
        ),
        make_assistant_msg(
            2,
            vec![
                Block::Reasoning {
                    text: "内部长思考...".to_string(),
                    signature: Some("sig".to_string()),
                },
                Block::SystemSquash {
                    summary: "已完成微事务 [#1~#2]".to_string(),
                    squashed_through_seq: 2,
                },
                Block::Text {
                    text: "已修复并验证。".to_string(),
                },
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

        // 纯函数确定性验证：连续执行两次，字节必须 100% 相同
        let out1 = assemble_sandwich(&input);
        let out2 = assemble_sandwich(&input);
        assert_eq!(out1.canonical_bytes, out2.canonical_bytes, "case={}", case.name);
        assert_eq!(out1.canonical_blob, out2.canonical_blob, "case={}", case.name);
        assert_eq!(out1.prefix_blob, out2.prefix_blob, "case={}", case.name);
        for clause in ["PREFETCH_CONTRACT", "不是上一轮", "Harness 从磁盘读取", "无需再 read/grep 重读核对", "未完成 / 无法判断", "只是线索", "不是事实", "与 (a) 的原文矛盾时，须自行调查"] {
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
        assert_eq!(out1.system_layers[0], assemble_sandwich(&next).system_layers[0], "prefetch state must not churn stable system prefix");

        assert_eq!(out1.system_layers.len(), case.expected_system_layer_count, "case={}", case.name);
        for needle in &case.expected_layer1_contains {
            assert!(out1.system_layers[0].contains(needle), "case={} missing {}", case.name, needle);
        }
        for needle in &case.expected_layer1_excludes {
            assert!(!out1.system_layers[0].contains(needle), "case={} unexpected {}", case.name, needle);
        }

        let has_thinking = out1.messages.iter().any(|m| {
            m.blocks.iter().any(|b| matches!(b, Block::Reasoning { .. }))
        });
        assert_eq!(has_thinking, case.expect_thinking_present, "case={}", case.name);

        let has_prefetch = out1.messages.iter().any(|m| {
            m.blocks.iter().any(|b| matches!(b, Block::PrefetchedContext { .. }))
        });
        assert_eq!(has_prefetch, case.expect_prefetch_present, "case={}", case.name);

        let has_squash = out1.messages.iter().any(|m| {
            m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. }))
        });
        assert_eq!(has_squash, case.expect_squash_present, "case={}", case.name);

        assert_eq!(
            out1.budget.bridge_overhead.counted_overhead_tokens,
            case.expect_claude_overhead,
            "case={}",
            case.name
        );
        assert_eq!(
            out1.budget.bridge_overhead.meets_min_cacheable_prefix,
            case.expect_meets_min_cache,
            "case={}",
            case.name
        );
    }

    // 同 epoch 追加 Layer 4 增量轮次时，前三层 prefix_blob 保持字节绝对锁定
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

#[test]
fn golden_image_ttl_folding_active_window() {
    let blob = BlobRef::from_bytes(b"fake-webp-bytes", "image/webp");
    let rev = blob.rev_short.clone();

    // 3 轮以内（age = 2 < 3）保留 Block::Image
    let msgs_3_turns = vec![
        make_user_msg(1, vec![Block::Image { blob: blob.clone(), alt_text: Some("登录页报错弹窗".to_string()) }]),
        make_user_msg(2, vec![Block::Text { text: "第2轮".to_string() }]),
        make_user_msg(3, vec![Block::Text { text: "第3轮".to_string() }]),
    ];
    let kept = fold_expired_images(&msgs_3_turns, DEFAULT_IMAGE_TTL_TURNS);
    assert!(matches!(kept[0].blocks[0], Block::Image { .. }));

    // 保留 3 轮后进入第 4 轮（age = 3 >= 3）自动折叠为单行摘要文本
    let mut msgs_4_turns = msgs_3_turns;
    msgs_4_turns.push(make_user_msg(4, vec![Block::Text { text: "第4轮".to_string() }]));
    let folded = fold_expired_images(&msgs_4_turns, DEFAULT_IMAGE_TTL_TURNS);
    match &folded[0].blocks[0] {
        Block::Text { text } => {
            assert_eq!(
                text,
                &format!("[图片附件 #{}: 已在第 #1 轮识别 -> 登录页报错弹窗]", rev)
            );
        }
        other => panic!("expected folded Block::Text, got {:?}", other),
    }
}

#[test]
fn golden_skeletal_tower_handoff_and_budget_scaling() {
    let fixture: TowerFixtureFile = serde_json::from_str(FIXTURE_TOWER).expect("parse tower fixture");

    for b in fixture.budget_scaling_cases {
        let tb = TowerBudget::for_effective_limit(b.effective_limit);
        assert_eq!(tb.total_tokens, b.expected_total);
        assert_eq!(tb.tier1_tokens, b.expected_t1);
        assert_eq!(tb.tier2_tokens, b.expected_t2);
        assert_eq!(tb.tier3_tokens, b.expected_t3);
    }

    for case in fixture.handoff_cases {
        let features = HarnessFeatures {
            enable_skeletal_handoff: case.enable_skeletal_handoff,
            ..HarnessFeatures::ultra_saver()
        };
        let caps = match case.backend.as_str() {
            "native_300" => RequestCapabilities::native_api(300),
            "claude_3600" => RequestCapabilities::claude_subscription(),
            "agy" => RequestCapabilities::agy_cli(),
            other => panic!("unknown backend: {}", other),
        };
        let limits = ContextLimits {
            limit_tokens: case.limit_tokens,
            agy_micro_window_ratio: case.agy_micro_window_ratio,
            ..ContextLimits::default()
        };

        let decision = evaluate_handoff(
            &limits,
            &caps,
            &features,
            case.model_window,
            case.max_output_reserve,
            case.current_usage_tokens,
            case.idle_secs,
        );
        assert_eq!(decision.effective_limit, case.expected_effective_limit, "case={}", case.name);
        let actual = match decision.action {
            HandoffAction::Disabled => "disabled",
            HandoffAction::None => "none",
            HandoffAction::Hint => "hint",
            HandoffAction::Urge => "urge",
            HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold } => "force_threshold",
            HandoffAction::ForceHandoff { reason: HandoffReason::CacheExpired } => "cache_expired",
            HandoffAction::ForceHandoff { .. } => "force_other",
            HandoffAction::MicroWindowRebuild => "micro_window_rebuild",
        };
        assert_eq!(actual, case.expected_action, "case={}", case.name);
    }
}

#[test]
fn retained_prefix_refreshes_the_budget_for_final_system_and_selected_tools() {
    use harness_context::sandwich::{estimate_tool_schema_tokens, retain_epoch_prefix};
    let mut caps = RequestCapabilities::claude_subscription();
    caps.min_cacheable_prefix_tokens = Some(1024);
    let input: SandwichInput = serde_json::from_value(json!({
        "epoch_no": 1, "features": HarnessFeatures::default(), "capabilities": caps,
        "model_window": 200_000, "max_output_reserve": 4096,
        "core_discipline": "keep evidence", "project_instructions": "", "directory_tree": "",
        "window_messages": [make_user_msg(1, vec![Block::Text { text: "ask".into() }])],
    })).unwrap();
    let mut assembled = assemble_sandwich(&input);
    let layer4 = assembled.budget.layer4_tokens;
    let layers = vec!["字".repeat(9_000), "rules".into(), "tower".into(), "extra".into()];
    let schema = json!({"mode":"retained","tools":[{"name":"lookup","description":"工".repeat(1100)}]});
    let system: u64 = layers.iter().map(|s| harness_context::estimate_tokens(s)).sum();
    retain_epoch_prefix(&mut assembled, layers.clone(), schema.clone());
    let overhead = assembled.budget.bridge_overhead.counted_overhead_tokens;
    assert_eq!(assembled.budget.layer1_tokens, 9_000 + overhead);
    assert_eq!(assembled.budget.additional_system_tokens, 2);
    assert!(assembled.budget.bridge_overhead.meets_min_cacheable_prefix);
    assert!(!assembled.budget.layer1_within_cap);
    assert_eq!(assembled.budget.tool_schema_tokens, estimate_tool_schema_tokens(&schema));
    assert_eq!(assembled.budget.total_tokens, system + overhead + layer4 + estimate_tool_schema_tokens(&schema));
    let envelope: serde_json::Value = serde_json::from_slice(&assembled.canonical_bytes).unwrap();
    assert_eq!(envelope["system_layers"], json!(layers));
    assert_eq!(envelope["tools_schema"], schema);

    retain_epoch_prefix(&mut assembled, vec!["OK".into()], json!({"tools":[]}));
    assert!(!assembled.budget.bridge_overhead.meets_min_cacheable_prefix);
    assert!(assembled.budget.layer1_within_cap);
    assert_eq!(assembled.budget.tool_schema_tokens, 0);
    assert_eq!(assembled.budget.total_tokens, 1 + overhead + layer4);
}

#[test]
fn golden_skeletal_tower_pins_dehydration_and_determinism() {
    let long_code = (1..=18)
        .map(|i| format!("let x{} = {};", i, i))
        .collect::<Vec<_>>()
        .join("\n");
    let short_code = (1..=5)
        .map(|i| format!("let y{} = {};", i, i))
        .collect::<Vec<_>>()
        .join("\n");
    let assistant_body = format!(
        "长代码块：\n```rust\n{}\n```\n短代码块：\n```rust\n{}\n```",
        long_code, short_code
    );
    let dehydrated = dehydrate_long_code_blocks(&assistant_body, 18);
    assert!(dehydrated.contains("[代码片段已归档 -> #18]"));
    assert!(dehydrated.contains("let y5 = 5;"));
    assert!(!dehydrated.contains("let x18 = 18;"));

    let img_blob = BlobRef::from_bytes(b"img-data", "image/png");
    let messages = vec![
        make_user_msg(1, vec![
            Block::Text { text: "请看截图".to_string() },
            Block::Image { blob: img_blob.clone(), alt_text: Some("panic 堆栈截图".to_string()) },
        ]),
        make_assistant_msg(2, vec![
            Block::Reasoning { text: "should be stripped".to_string(), signature: None },
            Block::ToolUse {
                call_id: CallId("c1".to_string()),
                name: "edit".to_string(),
                input: json!({"path": "src/main.rs"}),
                rationale: Some("修复边界条件".to_string()),
            },
            Block::Text { text: assistant_body },
        ], true),
        Message {
            id: MessageId("tool_res_3".to_string()),
            seq: 3,
            role: Role::Tool,
            blocks: vec![Block::ToolResult {
                call_id: CallId("c1".to_string()),
                content: "HUGE_RAW_TOOL_OUTPUT".to_string(),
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
        },
        make_user_msg(4, vec![Block::Text { text: "第2轮".to_string() }]),
        make_user_msg(5, vec![Block::Text { text: "第3轮".to_string() }]),
        make_user_msg(6, vec![Block::Text { text: "第4轮".to_string() }]),
    ];

    // 故意收紧 Tier 1 预算测试 📌 Pin 永驻不淘汰
    let tower_input = SkeletalTowerInput {
        budget: TowerBudget {
            total_tokens: 15_000,
            tier1_tokens: 40,
            tier2_tokens: 3_000,
            tier3_tokens: 10_000,
        },
        core_ledger_summary: "核心任务：完成 W03".to_string(),
        pinned_items: vec![PinnedItem {
            id: "pin_1".to_string(),
            kind: "decision".to_string(),
            title: "零生命周期约束".to_string(),
            content: "公开结构体禁止出现泛型生命周期 'a".to_string(),
            source_seq: Some(1),
        }],
        notes: vec![
            LedgerNoteEntry {
                id: "n_pin".to_string(),
                kind: "constraint".to_string(),
                task_key: Some("w03".to_string()),
                status: Some("active".to_string()),
                content: "Pinned note must stay".to_string(),
                evidence_seq: Some(2),
                is_pinned: true,
            },
            LedgerNoteEntry {
                id: "n_normal".to_string(),
                kind: "progress".to_string(),
                task_key: Some("w03".to_string()),
                status: Some("active".to_string()),
                content: "Non-pinned note trimmed under tight budget".to_string(),
                evidence_seq: Some(3),
                is_pinned: false,
            },
        ],
        hot_files: vec![HotFileEntry {
            path_display: "crates/context/src/lib.rs".to_string(),
            rev_short: "abcdef12".to_string(),
            last_touched_seq: 5,
            is_pinned: true,
        }],
        chapter_cards: vec![ChapterCard {
            id: "ch_1".to_string(),
            start_seq: 1,
            end_seq: 40,
            title: "初始化 Workspace".to_string(),
            user_quotes: vec!["严格按 4 层三明治拼装".to_string()],
            outcome_summary: "完成 W00 与 W02".to_string(),
            token_count: 60,
        }],
        messages,
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    };

    let features = HarnessFeatures::ultra_saver();
    let t1 = build_skeletal_tower(&tower_input, &features);
    let t2 = build_skeletal_tower(&tower_input, &features);
    assert_eq!(t1.rendered_text.as_bytes(), t2.rendered_text.as_bytes());
    assert!(t1.pinned_overflow);
    assert!(t1.tier1_text.contains("零生命周期约束"));
    assert!(t1.tier1_text.contains("Pinned note must stay"));
    assert!(t1.tier1_text.contains("crates/context/src/lib.rs"));
    assert!(!t1.tier1_text.contains("Non-pinned note trimmed under tight budget"));
    assert!(t1.tier2_text.contains("严格按 4 层三明治拼装"));
    assert!(t1.tier3_text.contains("[已执行 #2: edit (修复边界条件) -> 查详情调 h.history({seq:2})]"));
    assert!(t1.tier3_text.contains("[代码片段已归档 -> #2]"));
    assert!(t1.tier3_text.contains(&format!("[图片附件 #{}: 已在第 #1 轮识别 -> panic 堆栈截图]", img_blob.rev_short)));
    assert!(!t1.tier3_text.contains("should be stripped"));
    assert!(!t1.tier3_text.contains("HUGE_RAW_TOOL_OUTPUT"));

    let disabled = HarnessFeatures {
        enable_skeletal_handoff: false,
        ..HarnessFeatures::ultra_saver()
    };
    let t_off = build_skeletal_tower(&tower_input, &disabled);
    assert!(!t_off.enabled);
    assert!(t_off.rendered_text.is_empty());
}

#[test]
fn rewind_squash_prefers_transaction_tool_rationales_over_assistant_prose() {
    let tool = |seq, rationale: Option<&str>, argument: &str| Block::ToolUse {
        call_id: CallId::new(format!("call-{seq}")),
        name: "run_code".into(),
        input: json!({"rationale": argument}),
        rationale: rationale.map(str::to_owned),
    };
    let prose = |text: &str| Block::Text { text: text.into() };
    let mut input = RewindSquashInput {
        features: HarnessFeatures { enable_rewind_squash: true, ..HarnessFeatures::default() },
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId::new("ckpt-start")),
        tx_start_through_seq: 2,
        tx_start_native_ref: None,
        from_seq: 3,
        through_seq: 5,
        has_applied_file_writes: false,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["caller final response".into()],
        file_diffs: vec![],
        window_messages: vec![
            make_assistant_msg(2, vec![tool(2, Some("before transaction"), "")], true),
            make_assistant_msg(3, vec![prose("intermediate prose"), tool(3, Some("field rationale"), "ignored argument")], true),
            make_assistant_msg(4, vec![tool(4, None, "argument rationale")], true),
            make_assistant_msg(5, vec![prose("assistant fallback")], true),
            make_assistant_msg(6, vec![tool(6, Some("after transaction"), "")], true),
        ],
    };
    let summarize = |input: &RewindSquashInput| match assemble_rewind_squash(input) {
        SquashOutcome::Executed { summary, .. } => summary,
        other => panic!("expected squash, got {other:?}"),
    };
    let summary = summarize(&input);
    assert!(summary.contains("(Rationale): field rationale；argument rationale；caller final response\n"));
    for excluded in ["before transaction", "after transaction", "ignored argument", "intermediate prose", "assistant fallback"] {
        assert!(!summary.contains(excluded), "unexpected content: {excluded}");
    }

    input.rationales.clear();
    assert!(summarize(&input).contains("(Rationale): field rationale；argument rationale\n"));
    input.window_messages.retain(|msg| msg.seq != 3 && msg.seq != 4);
    assert!(summarize(&input).contains("(Rationale): assistant fallback\n"));
}

#[test]
fn golden_rewind_squash_cases_and_tx_start() {
    let ckpt = CheckpointId("ckpt_3".to_string());
    assert_eq!(should_mark_tx_start(1500, 1000, None, Some(&ckpt)), None);
    assert_eq!(should_mark_tx_start(1501, 1000, None, Some(&ckpt)), Some(ckpt.clone()));
    assert_eq!(should_mark_tx_start(3000, 1000, Some(&ckpt), Some(&ckpt)), None);

    let fixture: RewindFixtureFile = serde_json::from_str(FIXTURE_REWIND).expect("parse rewind fixture");
    let window_messages = vec![
        make_user_msg(10, vec![Block::Text { text: "old msg".to_string() }]),
        make_assistant_msg(12, vec![Block::Reasoning { text: "old think".to_string(), signature: None }, Block::Text { text: "ckpt msg".to_string() }], true),
        make_user_msg(14, vec![Block::Text { text: "explore 14".to_string() }]),
        make_assistant_msg(15, vec![Block::Text { text: "edit 15".to_string() }], true),
    ];

    for case in fixture.cases {
        let features = HarnessFeatures {
            enable_rewind_squash: case.enable_rewind_squash,
            enable_silent_preflight: case.enable_silent_preflight,
            ..HarnessFeatures::ultra_saver()
        };
        let capabilities = match case.backend.as_str() {
            "native_api" => RequestCapabilities::native_api(300),
            "claude_available" => RequestCapabilities::claude_subscription(),
            "claude_unavailable" => RequestCapabilities {
                rewind_available: false,
                ..RequestCapabilities::claude_subscription()
            },
            "agy" => RequestCapabilities::agy_cli(),
            other => panic!("unknown backend: {}", other),
        };
        let preflight_status = match case.preflight.as_str() {
            "not_run" => PreflightGateStatus::NotRun,
            "passed" => PreflightGateStatus::Passed,
            "failed" => PreflightGateStatus::Failed {
                diagnostics: vec!["error[E0308]: mismatched types".to_string()],
            },
            "skipped_timeout" => PreflightGateStatus::SkippedTimeout,
            other => panic!("unknown preflight: {}", other),
        };

        let diff_a = SquashedFileDiff {
            path: "src/parser.rs".to_string(),
            operation: "M".to_string(),
            pre_rev_short: "3a1f8c01".to_string(),
            post_rev_short: "a9f2b410".to_string(),
            lines_added: 6,
            lines_removed: 2,
            unified_diff_excerpt: String::new(),
        };
        let diff_b = SquashedFileDiff {
            path: "src/lib.rs".to_string(),
            operation: "M".to_string(),
            pre_rev_short: "11112222".to_string(),
            post_rev_short: "33334444".to_string(),
            lines_added: 1,
            lines_removed: 0,
            unified_diff_excerpt: String::new(),
        };

        let input1 = RewindSquashInput {
            features,
            capabilities,
            tx_start_checkpoint_id: if case.has_checkpoint { Some(ckpt.clone()) } else { None },
            tx_start_through_seq: 12,
            tx_start_native_ref: Some("native-uuid-12".to_string()),
            from_seq: 14,
            through_seq: 15,
            has_applied_file_writes: case.has_applied_file_writes,
            explicit_squash_requested: case.explicit_squash_requested,
            preflight_status,
            rationales: vec!["定位到 parser.rs:88 边界溢出".to_string()],
            file_diffs: vec![diff_a.clone(), diff_b.clone()],
            window_messages: window_messages.clone(),
        };
        let mut input2 = input1.clone();
        input2.file_diffs = vec![diff_b, diff_a]; // 颠倒 diff 顺序验证字节确定性

        let out1 = assemble_rewind_squash(&input1);
        let out2 = assemble_rewind_squash(&input2);
        assert_eq!(out1, out2, "case={} must be order-independent", case.name);

        match (case.expected_outcome.as_str(), out1) {
            ("skipped_disabled", SquashOutcome::SkippedDisabled) => {}
            ("rejected", SquashOutcome::Rejected(err)) => {
                assert_eq!(
                    Some(err.code.code_name().to_string()),
                    case.expected_rejection_code,
                    "case={}",
                    case.name
                );
            }
            ("degraded", SquashOutcome::DegradeToHandoffOnly { warning }) => {
                assert!(!warning.is_empty(), "case={}", case.name);
            }
            ("executed", SquashOutcome::Executed { command, rewound_messages, preflight_skipped_timeout, .. }) => {
                assert!(!preflight_skipped_timeout);
                assert!(matches!(command, BackendCommand::RewindTo { backend_checkpoint_ref: None, .. }));
                assert_eq!(rewound_messages.last().unwrap().seq, 15);
            }
            ("executed_skipped_timeout", SquashOutcome::Executed { summary, preflight_skipped_timeout, .. }) => {
                assert!(preflight_skipped_timeout);
                assert!(summary.contains("preflight_status = skipped"));
            }
            ("executed_with_native_ref", SquashOutcome::Executed { command, .. }) => {
                match command {
                    BackendCommand::RewindTo { backend_checkpoint_ref, .. } => {
                        assert_eq!(backend_checkpoint_ref.as_deref(), Some("native-uuid-12"));
                    }
                    other => panic!("unexpected command: {:?}", other),
                }
            }
            (expected, actual) => {
                panic!("case={}: expected {}, got {:?}", case.name, expected, actual);
            }
        }
    }
}

#[test]
fn regression_rewind_squash_preserves_pins_last_user_notes_suffix_and_tool_pairs() {
    let ckpt = CheckpointId("ckpt_12".to_string());

    // 审查示例 A：区间 (12, 15] 保留 Pin 消息与最后一轮用户输入，汇入 extracted_notes，并保留 seq > 15 的消息
    let mut pinned_user_14 = make_user_msg(
        14,
        vec![Block::Text {
            text: "按方案 A 修改并保留接口".to_string(),
        }],
    );
    pinned_user_14.is_pinned = true;

    let mut assistant_15 = make_assistant_msg(
        15,
        vec![Block::Text {
            text: "已完成修改".to_string(),
        }],
        true,
    );
    assistant_15.extracted_notes.push(NoteTag {
        kind: "progress".to_string(),
        task_key: Some("fix-api".to_string()),
        status: Some("active".to_string()),
        evidence_seq: Some(15),
        evidence_status: None,
        content: "接口已对齐，待补测试".to_string(),
    });

    let msg_16_after = make_user_msg(
        16,
        vec![Block::Text {
            text: "顺便跑一下单元测试".to_string(),
        }],
    );

    let input_a = RewindSquashInput {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(ckpt.clone()),
        tx_start_through_seq: 12,
        tx_start_native_ref: None,
        from_seq: 13,
        through_seq: 15,
        has_applied_file_writes: true,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["保留接口兼容性".to_string()],
        file_diffs: vec![],
        window_messages: vec![
            make_user_msg(10, vec![Block::Text { text: "前缀消息".to_string() }]),
            make_assistant_msg(12, vec![Block::Text { text: "封口检查点".to_string() }], true),
            make_assistant_msg(13, vec![Block::Text { text: "冗长探查过程".to_string() }], true),
            pinned_user_14,
            assistant_15,
            msg_16_after,
        ],
    };

    match assemble_rewind_squash(&input_a) {
        SquashOutcome::Executed { rewound_messages, summary, .. } => {
            let seqs: Vec<u64> = rewound_messages.iter().map(|m| m.seq).collect();
            assert!(seqs.contains(&10));
            assert!(seqs.contains(&12));
            assert!(!seqs.contains(&13), "中间探查应被折叠");
            assert!(seqs.contains(&14), "Pin/最后一轮用户输入必须保留");
            assert!(seqs.contains(&16), "seq > through_seq 的后续消息必须保留");
            assert!(summary.contains("fix-api"), "SystemSquash 必须汇入未闭合任务 note");
            assert!(summary.contains("接口已对齐，待补测试"));
            let squash_msg = rewound_messages
                .iter()
                .find(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. })))
                .expect("SystemSquash message");
            assert_eq!(squash_msg.extracted_notes.len(), 1);
            assert_eq!(squash_msg.extracted_notes[0].status.as_deref(), Some("active"));
        }
        other => panic!("unexpected outcome: {:?}", other),
    }

    // 审查示例 B：tx_start_through_seq 落在 ToolUse(#12) 与 ToolResult(#13) 之间时，边界必须前移保证 call_id 成对完整
    let tool_use_12 = make_assistant_msg(
        12,
        vec![Block::ToolUse {
            call_id: CallId("c1".to_string()),
            name: "run_code".to_string(),
            input: json!({"code": "read"}),
            rationale: Some("读取文件检查边界".to_string()),
        }],
        true,
    );
    let tool_res_13 = Message {
        id: MessageId("tool_13".to_string()),
        seq: 13,
        role: Role::Tool,
        blocks: vec![Block::ToolResult {
            call_id: CallId("c1".to_string()),
            content: "大体积探查输出".to_string(),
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
    let input_b = RewindSquashInput {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(ckpt),
        tx_start_through_seq: 12,
        tx_start_native_ref: None,
        from_seq: 13,
        through_seq: 15,
        has_applied_file_writes: true,
        explicit_squash_requested: false,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["修复完成".to_string()],
        file_diffs: vec![],
        window_messages: vec![
            make_user_msg(10, vec![Block::Text { text: "最初需求".to_string() }]),
            tool_use_12,
            tool_res_13,
            make_user_msg(14, vec![Block::Text { text: "按此修改".to_string() }]),
            make_assistant_msg(15, vec![Block::Text { text: "改好了".to_string() }], true),
        ],
    };
    match assemble_rewind_squash(&input_b) {
        SquashOutcome::Executed { rewound_messages, .. } => {
            let mut uses = BTreeSet::new();
            let mut results = BTreeSet::new();
            for m in &rewound_messages {
                for b in &m.blocks {
                    match b {
                        Block::ToolUse { call_id, .. } => { uses.insert(call_id.0.clone()); }
                        Block::ToolResult { call_id, .. } => { results.insert(call_id.0.clone()); }
                        _ => {}
                    }
                }
            }
            assert_eq!(uses, results, "绝不允许留下孤立的 ToolUse 或 ToolResult");
            assert!(rewound_messages.iter().any(|m| m.seq == 14));
        }
        other => panic!("unexpected outcome: {:?}", other),
    }
}

#[test]
fn regression_skeletal_tower_contiguous_suffix_last_user_pin_notes_and_budget_gate() {
    use harness_context::estimate_tokens;

    // 1. 审查 #2 示例 A：Tier 3 连续后缀不跳孔 + 必留最后一轮用户输入（截断在 char 边界）
    let long_err = "错误详情".repeat(80);
    let msgs_a = vec![
        make_user_msg(78, vec![Block::Text { text: "很早的消息78".to_string() }]),
        make_assistant_msg(79, vec![Block::Text { text: "很早的回复79".to_string() }], true),
        make_user_msg(80, vec![Block::Text { text: format!("最后一轮指令：{}", long_err) }]),
        make_assistant_msg(81, vec![Block::Text { text: "收到，正在处理。".to_string() }], true),
    ];
    let input_a = SkeletalTowerInput {
        budget: TowerBudget {
            total_tokens: 500,
            tier1_tokens: 60,
            tier2_tokens: 60,
            tier3_tokens: 120,
        },
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        notes: vec![],
        hot_files: vec![],
        chapter_cards: vec![],
        messages: msgs_a,
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    };
    let t_a = build_skeletal_tower(&input_a, &HarnessFeatures::ultra_saver());
    assert!(!t_a.tier3_text.contains("很早的消息78"), "不得跳孔收录早期消息");
    assert!(!t_a.tier3_text.contains("很早的回复79"), "不得跳孔收录早期消息");
    assert!(t_a.tier3_text.contains("[#80 USER]"), "最后一轮用户输入必须保留");
    assert!(t_a.tier3_text.contains("[#81 ASSISTANT]"));
    assert_eq!(t_a.chapter_compression_candidate_seqs, vec![78, 79]);

    // 2. 审查 #2 示例 B & 审查 #9：Message.is_pinned 永驻（不折叠图片、不脱水、不淘汰）+ 同 seq 去重修复
    let pin_img = BlobRef::from_bytes(b"pinned-img", "image/png");
    let pin_code = (1..=20).map(|i| format!("let v{} = {};", i, i)).collect::<Vec<_>>().join("\n");
    let mut pinned_msg_5 = make_assistant_msg(
        5,
        vec![
            Block::Image { blob: pin_img.clone(), alt_text: Some("架构图".to_string()) },
            Block::Text { text: format!("```rust\n{}\n```", pin_code) },
        ],
        true,
    );
    pinned_msg_5.is_pinned = true;
    pinned_msg_5.extracted_notes.push(NoteTag {
        kind: "decision".to_string(),
        task_key: Some("pin-note".to_string()),
        status: Some("active".to_string()),
        evidence_seq: Some(5),
        evidence_status: None,
        content: "已剥离正文后的结构化笔记".to_string(),
    });
    let msgs_b = vec![
        pinned_msg_5,
        make_user_msg(6, vec![Block::Text { text: "同序号较老的第一轮较长消息内容溢出".to_string() }]),
        make_user_msg(6, vec![Block::Text { text: "同seq第2条".to_string() }]),
        make_user_msg(7, vec![Block::Text { text: "第3轮".to_string() }]),
        make_user_msg(8, vec![Block::Text { text: "第4轮".to_string() }]),
        make_user_msg(9, vec![Block::Text { text: "第5轮".to_string() }]),
    ];
    let input_b = SkeletalTowerInput {
        budget: TowerBudget {
            total_tokens: 15_000,
            tier1_tokens: 2_000,
            tier2_tokens: 3_000,
            tier3_tokens: 45,
        },
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        notes: vec![],
        hot_files: vec![],
        chapter_cards: vec![],
        messages: msgs_b,
        image_ttl_turns: 3,
    };
    let t_b = build_skeletal_tower(&input_b, &HarnessFeatures::ultra_saver());
    assert!(t_b.tier1_text.contains("📌 保留图像"), "Pin 消息图片不得被 TTL 折叠");
    assert!(t_b.tier1_text.contains("let v20 = 20;"), "Pin 消息代码块不得脱水");
    assert!(t_b.tier1_text.contains("已剥离正文后的结构化笔记"), "补回 extracted_notes");
    assert_eq!(t_b.rendered_text.matches("let v20 = 20;").count(), 1);
    assert!(t_b.chapter_compression_candidate_seqs.contains(&6), "同 seq 被淘汰消息不得从候选集丢失");

    // 3. 审查 #2 示例 C & 审查 #5：Tier 1 未闭合任务优先 + evidence_seq 降序 + 摘要上限 + 总闸门 15k
    let mut notes_c = Vec::new();
    for i in 1..=60 {
        notes_c.push(LedgerNoteEntry {
            id: format!("done_{}", i),
            kind: "progress".to_string(),
            task_key: Some(format!("t_{}", i)),
            status: Some("done".to_string()),
            content: format!("已完成历史任务序号 {}", i),
            evidence_seq: Some(i),
            is_pinned: false,
        });
    }
    notes_c.push(LedgerNoteEntry {
        id: "active_99".to_string(),
        kind: "progress".to_string(),
        task_key: Some("current".to_string()),
        status: Some("active".to_string()),
        content: "未闭合的当前关键任务".to_string(),
        evidence_seq: Some(99),
        is_pinned: false,
    });
    let huge_summary = "长摘要".repeat(2000);
    let input_c = SkeletalTowerInput {
        budget: TowerBudget {
            total_tokens: 1_200,
            tier1_tokens: 400,
            tier2_tokens: 400,
            tier3_tokens: 400,
        },
        core_ledger_summary: huge_summary,
        pinned_items: vec![],
        notes: notes_c,
        hot_files: vec![],
        chapter_cards: vec![],
        messages: vec![make_user_msg(100, vec![Block::Text { text: "继续".to_string() }])],
        image_ttl_turns: 3,
    };
    let t_c = build_skeletal_tower(&input_c, &HarnessFeatures::ultra_saver());
    assert!(t_c.tier1_tokens <= 400, "core_ledger_summary 不得无上限绕过 tier1_tokens");
    assert!(t_c.total_tokens <= 1_200, "总体积不得突破 budget.total_tokens");

    // 去掉超大摘要单独测未闭合任务优先保留
    let mut input_c2 = input_c;
    input_c2.core_ledger_summary = String::new();
    let t_c2 = build_skeletal_tower(&input_c2, &HarnessFeatures::ultra_saver());
    assert!(t_c2.tier1_text.contains("未闭合的当前关键任务"));
    assert!(t_c2.tier1_tokens <= 400);
    assert_eq!(estimate_tokens(&t_c2.tier1_text), t_c2.tier1_tokens);
}

#[test]
fn regression_dehydrate_8_space_pseudo_closing_fence() {
    let mut lines = vec![
        "代码示例如下：".to_string(),
        "```rust".to_string(),
        "fn demo() {".to_string(),
        "        ```".to_string(),
    ];
    for i in 1..=15 {
        lines.push(format!("    let line_{} = {};", i, i));
    }
    lines.push("}".to_string());
    lines.push("```".to_string());
    lines.push("正文结尾。".to_string());

    let text = lines.join("\n");
    let out = dehydrate_long_code_blocks(&text, 42);
    assert!(out.contains("[代码片段已归档 -> #42]"));
    assert!(!out.contains("let line_15 = 15;"));
    assert!(out.contains("正文结尾。"));
}

#[test]
fn regression_dehydrate_container_fences_count_body_lines_only() {
    // 引用块与 `10.` 列表项内的围栏：闭合行带容器前缀，不得被计为正文行。
    let fenced = |opener: &str, prefix: &str, body: usize| {
        let mut lines = vec![format!("{}```rust", opener)];
        for i in 1..=body {
            lines.push(format!("{}let line_{} = {};", prefix, i, i));
        }
        lines.push(format!("{}```", prefix));
        lines.push(String::new());
        lines.push("正文结尾。".to_string());
        lines.join("\n")
    };

    for (opener, prefix) in [("> ", "> "), ("10. ", "    ")] {
        let kept = dehydrate_long_code_blocks(&fenced(opener, prefix, 15), 7);
        assert!(!kept.contains("[代码片段已归档"), "opener={:?} out={}", opener, kept);
        assert!(kept.contains("let line_15 = 15;"), "opener={:?}", opener);

        let archived = dehydrate_long_code_blocks(&fenced(opener, prefix, 16), 7);
        assert!(archived.contains("[代码片段已归档 -> #7]"), "opener={:?} out={}", opener, archived);
        assert!(!archived.contains("let line_16 = 16;"), "opener={:?}", opener);
        assert!(archived.contains("正文结尾。"), "opener={:?}", opener);
    }
}

#[test]
fn regression_handoff_float_precision_and_small_window() {
    // 示例 A：40_000 / 100_000 精确等于 0.40_f32 不得因 f32->f64 精度漂移漏判
    let limits_a = ContextLimits {
        limit_tokens: 100_000,
        agy_micro_window_ratio: Some(0.40_f32),
        ..ContextLimits::default()
    };
    let dec_a = evaluate_handoff(
        &limits_a,
        &RequestCapabilities::agy_cli(),
        &HarnessFeatures::ultra_saver(),
        200_000,
        16_000,
        40_000,
        0,
    );
    assert_eq!(dec_a.effective_limit, 100_000);
    assert_eq!(dec_a.action, HandoffAction::MicroWindowRebuild);

    // 示例 B：89_999_998 / 100_000_000 未达 90%，不得因 0.90_f32 < 0.90 提前强制换窗
    let limits_b = ContextLimits {
        limit_tokens: 100_000_000,
        ..ContextLimits::default()
    };
    let dec_b_below = evaluate_handoff(
        &limits_b,
        &RequestCapabilities::native_api(300),
        &HarnessFeatures::ultra_saver(),
        200_000_000,
        16_000,
        89_999_998,
        0,
    );
    assert_eq!(dec_b_below.action, HandoffAction::Urge);
    let dec_b_exact = evaluate_handoff(
        &limits_b,
        &RequestCapabilities::native_api(300),
        &HarnessFeatures::ultra_saver(),
        200_000_000,
        16_000,
        90_000_000,
        0,
    );
    assert_eq!(
        dec_b_exact.action,
        HandoffAction::ForceHandoff { reason: HandoffReason::ForceThreshold }
    );

    // 示例 C：小窗口 model_window=24_000, max_output_reserve=4_000 不得归零死循环换窗
    let dec_c = evaluate_handoff(
        &ContextLimits::default(),
        &RequestCapabilities::native_api(300),
        &HarnessFeatures::ultra_saver(),
        24_000,
        4_000,
        100,
        0,
    );
    assert!(dec_c.effective_limit > 0);
    assert_eq!(dec_c.action, HandoffAction::None);
}

#[test]
fn regression_crlf_normalization_and_layer4_safety() {
    // 1. 审查 #7：CRLF (\r\n) 与 LF (\n) 输入产生 100% 相同字节与 BLAKE3 哈希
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
        window_messages: vec![make_user_msg(
            1,
            vec![Block::Text { text: format!("hello{}world", nl) }],
        )],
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
    assert_eq!(out_lf.canonical_bytes, out_crlf.canonical_bytes);
    assert_eq!(out_lf.canonical_blob, out_crlf.canonical_blob);
    assert_eq!(out_lf.prefix_blob, out_crlf.prefix_blob);

    // 2. 审查 #8：不原地修改早期已封口 User(#1)，且剥离块后不残留 blocks: [] 空消息、并清理失效 canonical_bytes_ref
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
    let features_no_squash = HarnessFeatures {
        enable_rewind_squash: false,
        ..HarnessFeatures::ultra_saver()
    };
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
        available_tier_models: tier_models,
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
#[test]
fn regression_tier3_last_user_budget_prefix_and_no_hole() {
    // 1. 预算不足且 lu_idx 后还有 assistant 消息：先驱逐 #81 腾预算，保留 "[#80 USER] " 前缀 + 正文前缀，且不超 tier3_tokens
    let long_user = "请修复鉴权边界条件并在完成后补充回归测试验证整个调用链路的兼容性与错误码返回".repeat(8);
    let reply_81 = "已收到指令，正在分析相关文件以及调用链路并准备重构，请稍等片刻以完成当前扫描。".repeat(3);
    let input_1 = SkeletalTowerInput {
        budget: TowerBudget { total_tokens: 500, tier1_tokens: 100, tier2_tokens: 100, tier3_tokens: 100 },
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        notes: vec![],
        hot_files: vec![],
        chapter_cards: vec![],
        messages: vec![
            make_user_msg(80, vec![Block::Text { text: long_user }]),
            make_assistant_msg(81, vec![Block::Text { text: reply_81 }], true),
        ],
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    };
    let t_1 = build_skeletal_tower(&input_1, &HarnessFeatures::ultra_saver());
    assert!(t_1.tier3_tokens <= 100, "Tier3 不得超出 budget_tokens(100): {}", t_1.tier3_tokens);
    assert!(t_1.total_tokens <= 500, "总用量不得超出 total_tokens(500): {}", t_1.total_tokens);
    assert!(t_1.tier3_text.contains("[#80 USER] 请修复"), "必须保留完整 [#80 USER] 前缀及至少一部分正文: {}", t_1.tier3_text);
    assert!(!t_1.tier3_text.contains("[#81 ASSISTANT]"), "预算不够时应先驱逐 lu_idx 之后的 #81");
    assert!(t_1.chapter_compression_candidate_seqs.contains(&81));

    // 2. 不得二次跳孔：[User(#80, ~20 tok), Assistant(#81, ~200 tok), Assistant(#82, ~20 tok)] @ budget=100
    let huge_81 = "探查日志详情内容需要非常长才能独占超过一百个标记从而触发截断保护机制。".repeat(8);
    let input_2 = SkeletalTowerInput {
        budget: TowerBudget { total_tokens: 500, tier1_tokens: 100, tier2_tokens: 100, tier3_tokens: 100 },
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        notes: vec![],
        hot_files: vec![],
        chapter_cards: vec![],
        messages: vec![
            make_user_msg(80, vec![Block::Text { text: "最后一轮用户问题".to_string() }]),
            make_assistant_msg(81, vec![Block::Text { text: huge_81 }], true),
            make_assistant_msg(82, vec![Block::Text { text: "尾巴短回复".to_string() }], true),
        ],
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    };
    let t_2 = build_skeletal_tower(&input_2, &HarnessFeatures::ultra_saver());
    assert!(t_2.tier3_tokens <= 100, "Tier3 不得超预算: {}", t_2.tier3_tokens);
    assert!(t_2.tier3_text.contains("[#80 USER] 最后一轮用户问题"));
    assert!(!t_2.tier3_text.contains("[#82 ASSISTANT]"), "不得跳过被淘汰的 #81 而保留更后面的 #82 造成二次跳孔: {}", t_2.tier3_text);
    assert!(!t_2.tier3_text.contains("[#81 ASSISTANT]"));
    assert_eq!(t_2.chapter_compression_candidate_seqs, vec![81, 82]);
}

#[test]
fn regression_rewind_squash_post_boundary_tool_pairing() {
    // 复审示例：through_seq=15 落在 ToolUse(#15, call_id=c1) 与 ToolResult(#16, call_id=c1) 之间
    let ckpt = CheckpointId("ckpt_12".to_string());
    let input = RewindSquashInput {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(ckpt),
        tx_start_through_seq: 12,
        tx_start_native_ref: None,
        from_seq: 13,
        through_seq: 15,
        has_applied_file_writes: true,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["保留工具调用成对完整性".to_string()],
        file_diffs: vec![],
        window_messages: vec![
            make_user_msg(10, vec![Block::Text { text: "前缀任务".to_string() }]),
            make_assistant_msg(12, vec![Block::Text { text: "基线检查点".to_string() }], true),
            make_assistant_msg(13, vec![Block::Text { text: "冗长探查步骤".to_string() }], true),
            make_assistant_msg(
                15,
                vec![Block::ToolUse {
                    call_id: CallId("c1".to_string()),
                    name: "run_code".to_string(),
                    input: json!({"code": "check"}),
                    rationale: Some("检查配对边界".to_string()),
                }],
                true,
            ),
            Message {
                id: MessageId("tool_16".to_string()),
                seq: 16,
                role: Role::Tool,
                blocks: vec![Block::ToolResult {
                    call_id: CallId("c1".to_string()),
                    content: "检查通过".to_string(),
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
            },
        ],
    };
    match assemble_rewind_squash(&input) {
        SquashOutcome::Executed { rewound_messages, .. } => {
            let seqs: Vec<u64> = rewound_messages.iter().map(|m| m.seq).collect();
            assert!(seqs.contains(&10) && seqs.contains(&12));
            assert!(!seqs.contains(&13), "#13 探查应被折叠");
            assert!(seqs.contains(&15) && seqs.contains(&16), "ToolUse(#15) 与 ToolResult(#16) 必须成对保留");
            let squash_idx = rewound_messages
                .iter()
                .position(|m| m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. })))
                .expect("SystemSquash 必须存在");
            let idx_15 = rewound_messages.iter().position(|m| m.seq == 15).unwrap();
            let idx_16 = rewound_messages.iter().position(|m| m.seq == 16).unwrap();
            assert!(squash_idx < idx_15, "SystemSquash 不得插在 #15 与 #16 中间: seqs={:?}", seqs);
            assert_eq!(idx_15 + 1, idx_16, "#15 ToolUse 与 #16 ToolResult 必须紧邻配对");
        }
        other => panic!("unexpected outcome: {:?}", other),
    }
}

#[test]
fn everything_the_user_said_during_a_task_survives_its_squash() {
    let user = |seq, text: &str| make_user_msg(seq, vec![Block::Text { text: text.to_string() }]);
    let assistant = |seq, text: &str| make_assistant_msg(seq, vec![Block::Text { text: text.to_string() }], true);
    match assemble_rewind_squash(&RewindSquashInput {
        features: HarnessFeatures::ultra_saver(),
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId("ckpt_1".to_string())),
        tx_start_through_seq: 1,
        tx_start_native_ref: None,
        from_seq: 2,
        through_seq: 6,
        has_applied_file_writes: true,
        explicit_squash_requested: false,
        preflight_status: PreflightGateStatus::NotRun,
        rationales: vec![],
        file_diffs: vec![],
        window_messages: vec![
            user(1, "修登录页"),
            assistant(2, "先看代码"),
            user(3, "不要动数据库"),
            assistant(4, "改好了一半"),
            user(5, "顺便改下标题"),
            assistant(6, "都改好了"),
        ],
    }) {
        SquashOutcome::Executed { rewound_messages, .. } => {
            let said: Vec<u64> = rewound_messages.iter().filter(|m| m.is_real_user_input()).map(|m| m.seq).collect();
            assert_eq!(said, [1, 3, 5]);
            assert!(!rewound_messages.iter().any(|m| matches!(m.seq, 2 | 4)), "the steps in between are still folded");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[test]
fn regression_note_parser_stray_backtick_parity_recompute() {
    // 复审示例：note 体内含孤立反引号，闭合后必须重算后缀代码掩码，否则第二条被吞且行内代码里的假笔记被误提
    let input = concat!(
        "<note kind=\"decision\" evidence=\"1\">勿用 ` 符号</note> ",
        "见 `README.md`，",
        "<note kind=\"progress\" evidence=\"1\">第二条真实笔记</note> ",
        "见 `lib.rs`，",
        "`<note kind=\"constraint\" evidence=\"1\">假笔记</note>`"
    );
    let mut seqs = BTreeSet::new();
    seqs.insert(1);
    let res = extract_notes_with_seqs(input, &HarnessFeatures::ultra_saver(), &seqs);
    assert!(res.diagnostics.is_empty(), "不应有合法 note 被拒: {:?}", res.diagnostics);
    let contents: Vec<&str> = res.notes.iter().map(|n| n.content.as_str()).collect();
    assert_eq!(contents, vec!["勿用 ` 符号", "第二条真实笔记"]);
}

#[test]
fn regression_effective_context_limit_monotonic_no_cliff() {
    let limits = ContextLimits::default();
    // 20_000 -> 20_001 不得断崖跌成 1，且整体随 available 单调不减、永不超 available 与 limit_tokens
    let eff_20000 = effective_context_limit(&limits, 24_000, 4_000);
    let eff_20001 = effective_context_limit(&limits, 24_001, 4_000);
    let eff_21000 = effective_context_limit(&limits, 25_000, 4_000);
    assert_eq!(eff_20000, 15_000);
    assert_eq!(eff_20001, 15_000, "available=20_001 不得跌落到 1");
    assert_eq!(eff_21000, 15_750);
    let mut prev = 0;
    for (idx, available) in (0..=200_000u64).step_by(500).enumerate() {
        let eff = effective_context_limit(&limits, available + 4_000, 4_000);
        assert!(eff <= limits.limit_tokens, "available={}: eff={} > limit={}", available, eff, limits.limit_tokens);
        if available > 0 {
            assert!(eff <= available, "available={}: eff={} > available", available, eff);
        }
        assert!(eff >= prev, "网格非单调(#{} available={}): {} < {}", idx, available, eff, prev);
        prev = eff;
    }
    for available in [0, 1, 19_999, 20_000, 20_001, 20_002, 50_000, 199_999] {
        let eff = effective_context_limit(&limits, available + 4_000, 4_000);
        let eff_next = effective_context_limit(&limits, available + 4_001, 4_000);
        assert!(eff <= limits.limit_tokens);
        if available > 0 {
            assert!(eff <= available);
        }
        assert!(eff_next >= eff, "非单调: eff({})={} > eff({})={}", available, eff, available + 1, eff_next);
    }
}

#[test]
fn regression_skeletal_and_rewind_edge_cases_zero_single_all_pinned() {
    let features = HarnessFeatures::ultra_saver();
    // 1. 预算为 0：不 panic，Tier2 与 Tier3 为空
    let zero_out = build_skeletal_tower(
        &SkeletalTowerInput {
            budget: TowerBudget { total_tokens: 0, tier1_tokens: 0, tier2_tokens: 0, tier3_tokens: 0 },
            core_ledger_summary: String::new(),
            pinned_items: vec![],
            notes: vec![],
            hot_files: vec![],
            chapter_cards: vec![],
            messages: vec![
                make_user_msg(1, vec![Block::Text { text: "问题".to_string() }]),
                make_assistant_msg(2, vec![Block::Text { text: "回答".to_string() }], true),
            ],
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        },
        &features,
    );
    assert_eq!(zero_out.tier2_tokens, 0);
    assert_eq!(zero_out.tier3_tokens, 0);
    assert!(zero_out.tier2_text.is_empty());
    assert!(zero_out.tier3_text.is_empty());

    // 2. 只有一条消息：SkeletalTower 保留该唯一用户消息；RewindSquash 保留不报错
    let single_msg = make_user_msg(1, vec![Block::Text { text: "只有这一条用户输入消息内容较长用于检查单条边界".to_string() }]);
    let single_tower = build_skeletal_tower(
        &SkeletalTowerInput {
            budget: TowerBudget { total_tokens: 200, tier1_tokens: 50, tier2_tokens: 50, tier3_tokens: 18 },
            core_ledger_summary: String::new(),
            pinned_items: vec![],
            notes: vec![],
            hot_files: vec![],
            chapter_cards: vec![],
            messages: vec![single_msg.clone()],
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        },
        &features,
    );
    assert!(single_tower.tier3_tokens <= 18);
    assert!(single_tower.tier3_text.contains("[#1 USER]"));
    let single_rewind = assemble_rewind_squash(&RewindSquashInput {
        features: features.clone(),
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId("ckpt_0".to_string())),
        tx_start_through_seq: 0,
        tx_start_native_ref: None,
        from_seq: 1,
        through_seq: 1,
        has_applied_file_writes: false,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::NotRun,
        rationales: vec![],
        file_diffs: vec![],
        window_messages: vec![single_msg],
    });
    match single_rewind {
        SquashOutcome::Executed { rewound_messages, .. } => {
            assert_eq!(
                rewound_messages
                    .iter()
                    .filter(|m| m.seq == 1 && m.role == Role::User && !m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. })))
                    .count(),
                1
            );
        }
        other => panic!("unexpected single-msg rewind outcome: {:?}", other),
    }

    // 3. 全部 Pin：SkeletalTower 全部保留且 pinned_overflow=true、候选压缩集为空；RewindSquash 全部保留
    let mut p1 = make_user_msg(1, vec![Block::Text { text: "第一条核心约束不可丢弃".repeat(4) }]);
    p1.is_pinned = true;
    let mut p2 = make_assistant_msg(2, vec![Block::Text { text: "第二条核心结论不可丢弃".repeat(4) }], true);
    p2.is_pinned = true;
    let all_pinned_tower = build_skeletal_tower(
        &SkeletalTowerInput {
            budget: TowerBudget { total_tokens: 100, tier1_tokens: 20, tier2_tokens: 20, tier3_tokens: 15 },
            core_ledger_summary: String::new(),
            pinned_items: vec![],
            notes: vec![],
            hot_files: vec![],
            chapter_cards: vec![],
            messages: vec![p1.clone(), p2.clone()],
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        },
        &features,
    );
    assert!(all_pinned_tower.pinned_overflow);
    assert!(all_pinned_tower.chapter_compression_candidate_seqs.is_empty());
    assert!(all_pinned_tower.tier1_text.contains("[MSG #1]") && all_pinned_tower.tier1_text.contains("[MSG #2]"));
    assert!(all_pinned_tower.rendered_text.contains("第一条核心约束不可丢弃") && all_pinned_tower.rendered_text.contains("第二条核心结论不可丢弃"));
    let all_pinned_rewind = assemble_rewind_squash(&RewindSquashInput {
        features,
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId("ckpt_0".to_string())),
        tx_start_through_seq: 0,
        tx_start_native_ref: None,
        from_seq: 1,
        through_seq: 2,
        has_applied_file_writes: true,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["全部Pin保留测试".to_string()],
        file_diffs: vec![],
        window_messages: vec![p1, p2],
    });
    match all_pinned_rewind {
        SquashOutcome::Executed { rewound_messages, .. } => {
            let seqs: Vec<u64> = rewound_messages.iter().map(|m| m.seq).collect();
            assert!(seqs.contains(&1) && seqs.contains(&2));
        }
        other => panic!("unexpected all-pinned rewind outcome: {:?}", other),
    }
}

#[test]
fn chapter_card_compression_is_deterministic_capped_and_preserves_quotes() {
    use harness_context::compress_messages_to_chapter_card;

    let make_msg = |seq: u64, role: Role, text: &str, pinned: bool| Message {
        id: MessageId(format!("cc-{seq}")),
        seq,
        role,
        blocks: vec![Block::Text {
            text: text.to_string(),
        }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: if role == Role::User {
            Provenance::User { device_id: DeviceId::new("chapter-reader") }
        } else {
            Provenance::CoreSynthetic
        },
        is_pinned: pinned,
        complete: true,
        native_items: vec![],
    };

    let long_body_crlf = format!("确认回退协议设计\r\n{}", "细节描述 ".repeat(260));
    let long_body_lf = long_body_crlf.replace("\r\n", "\n");

    let msgs_crlf = vec![
        make_msg(1, Role::User, &long_body_crlf, false),
        make_msg(2, Role::Assistant, "已分析 Store checkpoint 表约束\r\n下一步补测试", false),
        make_msg(3, Role::User, "这条是 Pin 核心要求不能进 ChapterCard", true),
    ];
    let msgs_lf = vec![
        make_msg(1, Role::User, &long_body_lf, false),
        make_msg(2, Role::Assistant, "已分析 Store checkpoint 表约束\n下一步补测试", false),
        make_msg(3, Role::User, "这条是 Pin 核心要求不能进 ChapterCard", true),
    ];

    let card_crlf = compress_messages_to_chapter_card("chap-1", &msgs_crlf, &[1, 2, 3])
        .expect("chapter card should be produced");
    let card_lf = compress_messages_to_chapter_card("chap-1", &msgs_lf, &[1, 2, 3])
        .expect("chapter card should be produced");

    assert_eq!(card_crlf, card_lf);
    assert_eq!((card_crlf.start_seq, card_crlf.end_seq), (1, 2));
    assert!(!card_crlf.user_quotes.is_empty());
    assert!(card_crlf.user_quotes[0].contains("确认回退协议设计"));
    assert!(card_crlf.token_count <= 350);
    assert!(harness_context::estimate_tokens(&card_crlf.outcome_summary) <= 350);
    assert!(compress_messages_to_chapter_card("chap-pin-only", &msgs_lf, &[3]).is_none());

    // API role is User for notifications too. Neither their text nor a child message
    // may consume a quote slot or become the title, even if there are three first.
    let mut automated = [
        make_msg(4, Role::User, "Task completed", false),
        make_msg(5, Role::User, "Quota warning", false),
        make_msg(6, Role::User, "Child output", false),
    ];
    automated[0].source = Provenance::CoreSynthetic;
    automated[1].source = Provenance::CoreSynthetic;
    automated[2].source = Provenance::Subagent { job_id: harness_types::JobId::new("child") };
    let mut messages = automated.to_vec();
    messages.push(make_msg(7, Role::User, "Render on GPU", false));
    messages.push(make_msg(8, Role::User, "Quota reset confirmed", false));
    let card = compress_messages_to_chapter_card("mixed", &messages, &[4, 5, 6, 7, 8]).unwrap();
    assert_eq!((card.start_seq, card.end_seq), (4, 8));
    assert_eq!(card.title, "Render on GPU");
    assert_eq!(card.user_quotes, ["#7 Render on GPU", "#8 Quota reset confirmed"]);

    // Over the card's limit the oldest words go first, and the newest always stay.
    let long: Vec<_> = (20..30).map(|seq| make_msg(seq, Role::User, &format!("要求{seq}：{}", "细节".repeat(80)), false)).collect();
    let card = compress_messages_to_chapter_card("long", &long, &(20..30).collect::<Vec<_>>()).unwrap();
    assert!(card.user_quotes.last().unwrap().starts_with("#29 要求29"));
    assert!(!card.user_quotes.iter().any(|q| q.starts_with("#20 ")));
    assert!(card.user_quotes.iter().map(|q| harness_context::estimate_tokens(q)).sum::<u64>() <= 350);
}

#[test]
fn a_new_window_keeps_words_not_placeholders() {
    let tool = |seq, rationale: Option<&str>| make_assistant_msg(seq, vec![Block::ToolUse {
        call_id: CallId::new(format!("call-{seq}")), name: "run_code".into(), input: json!({}),
        rationale: rationale.map(str::to_owned),
    }], true);
    let notice = |seq, payload: serde_json::Value| {
        let mut msg = make_user_msg(seq, vec![Block::Text { text: format!("<task-notification>\n{}", "x".repeat(4_000)) }]);
        msg.source = Provenance::CoreSynthetic;
        msg.native_items.push(harness_types::NativeItem { backend: "harness".into(), kind: "job_notification".into(), payload });
        msg
    };
    let card = |id: &str, seq, quotes: &[&str]| ChapterCard {
        id: id.into(), start_seq: seq, end_seq: seq + 5, title: "旧标题".into(),
        user_quotes: quotes.iter().map(|q| q.to_string()).collect(), outcome_summary: "旧步骤摘要".into(), token_count: 350,
    };
    let input = SkeletalTowerInput {
        budget: TowerBudget::default(), core_ledger_summary: String::new(), pinned_items: vec![], notes: vec![],
        hot_files: (0..30).map(|i| HotFileEntry { path_display: format!("f{i}"), rev_short: "r".into(), last_touched_seq: i, is_pinned: false }).collect(),
        chapter_cards: vec![card("a", 1, &["#2 先别合并"]), card("c", 1, &["#2 先别合并，\n等我说"]), card("b", 10, &[]), card("d", 20, &["继续"]), card("e", 30, &["继续"])],
        messages: vec![
            make_user_msg(20, vec![Block::Text { text: "按方案做".into() }]),
            tool(21, None), tool(22, Some("  ")), tool(23, Some("改重叠判断")),
            notice(24, json!({"job_kind":"run_code","status":"failed","command":"cargo test\n-p a","summary":"{\"ok\":false}","error":"exit 1"})),
            notice(25, json!({"jobs":[{"summary":"子代理 a 成功：第一行\n第二行"},{"summary":"子代理 b 失败：超时"}]})),
            notice(26, json!({})),
            make_assistant_msg(27, vec![Block::Text { text: "已完成".into() }], true),
        ],
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    };
    let tower = build_skeletal_tower(&input, &HarnessFeatures::ultra_saver());
    assert_eq!(tower.tier2_text, "[L3.2 更早的用户原话]\n- #2 先别合并， 等我说\n- [#30-#35] 继续");
    assert_eq!(tower.tier1_text.matches("[HOT]").count(), 20);
    assert!(tower.tier1_text.contains("f29 ") && !tower.tier1_text.contains("f9 "));
    let lines: Vec<_> = tower.tier3_text.lines().skip(1).collect();
    assert_eq!(lines, [
        "[#20 USER] 按方案做",
        "[#23 ASSISTANT] [已执行 #23: run_code (改重叠判断) -> 查详情调 h.history({seq:23})]",
        "[#24 NOTICE] run_code failed: cargo test (exit 1)",
        "[#25 NOTICE] 子代理 a 成功：第一行 · 子代理 b 失败：超时",
        "[#26 NOTICE] <task-notification>",
        "[#27 ASSISTANT] 已完成",
    ]);
}

#[test]
fn handoff_input_usage_includes_cache_read_and_known_write_excludes_output() {
    use harness_context::compute_handoff_input_usage;
    use harness_types::TokenUsage;

    let caps = RequestCapabilities::native_api(100_000);
    let features = HarnessFeatures::default();
    let limits = ContextLimits::default();

    // 5k uncached input + 90k cache_read + 1k output, cache_write_known = false -> 95k input -> ForceHandoff
    let u1 = TokenUsage {
        input_tokens: 5_000,
        output_tokens: 1_000,
        cache_read_tokens: 90_000,
        cache_write_tokens: 4_000,
        reasoning_tokens: None,
        cache_write_known: false,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: None,
    };
    let h1 = compute_handoff_input_usage(&u1);
    assert_eq!(h1.total_input_tokens, 95_000);
    assert!(!h1.cache_write_known);
    let d1 = evaluate_handoff(&limits, &caps, &features, 100_000, 0, h1.total_input_tokens, 0);
    assert_eq!(
        d1.action,
        HandoffAction::ForceHandoff {
            reason: HandoffReason::ForceThreshold,
        }
    );

    // known cache write 3k added; large output excluded -> 5k + 10k + 3k = 18k -> None
    let u2 = TokenUsage {
        input_tokens: 5_000,
        output_tokens: 90_000,
        cache_read_tokens: 10_000,
        cache_write_tokens: 3_000,
        reasoning_tokens: None,
        cache_write_known: true,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        cache_write_30m_tokens: None,
        cache_write_12h_tokens: None,
        quota_bucket_id: None,
    };
    let h2 = compute_handoff_input_usage(&u2);
    assert_eq!(h2.total_input_tokens, 18_000);
    assert!(h2.cache_write_known);
    let d2 = evaluate_handoff(&limits, &caps, &features, 100_000, 0, h2.total_input_tokens, 0);
    assert_eq!(d2.action, HandoffAction::None);
}

#[test]
fn rewind_squash_summary_merges_rewrites_and_caps_size() {
    let long = |tag: &str| format!("# {tag} heading\n{}", "x = 1  # comment line\n".repeat(300));
    let excerpt = |b: &str, a: &str| format!("--- snapshot before\n{}\n+++ snapshot after\n{}", b, a);
    let diff = |path: &str, op: &str, pre: &str, post: &str, add: u32, rm: u32, ex: String| SquashedFileDiff {
        path: path.into(), operation: op.into(), pre_rev_short: pre.into(), post_rev_short: post.into(),
        lines_added: add, lines_removed: rm, unified_diff_excerpt: ex,
    };
    let mut diffs = vec![
        // a.py: create -> replace -> replace (3 versions)
        diff("a.py", "create", "absent", "a1", 10, 0, excerpt("", &format!("FIRST_BEFORE{}", long("a1")))),
        diff("a.py", "replace", "a1", "a2", 12, 10, excerpt(&long("a1"), &long("a2"))),
        diff("a.py", "replace", "a2", "a3", 14, 12, excerpt(&long("a2"), "LAST_AFTER v3")),
        // b.py: A -> B -> A (returns to original content)
        diff("b.py", "replace", "bA", "bB", 2, 1, excerpt("orig", "mid")),
        diff("b.py", "replace", "bB", "bA", 1, 2, excerpt("mid", "orig")),
    ];
    for i in 0..40 {
        diffs.push(diff(&format!("many/f{i:02}.rs"), "replace", &format!("p{i}"), &format!("q{i}"), 1, 1, excerpt(&long("old"), &long("new"))));
    }
    let mut input = RewindSquashInput {
        features: HarnessFeatures { enable_rewind_squash: true, ..HarnessFeatures::default() },
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId::new("ckpt-start")),
        tx_start_through_seq: 2,
        tx_start_native_ref: None,
        from_seq: 3,
        through_seq: 5,
        has_applied_file_writes: true,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["r".into()],
        file_diffs: diffs.clone(),
        window_messages: vec![make_assistant_msg(4, vec![Block::Text { text: "x".into() }], true)],
    };
    let summarize = |input: &RewindSquashInput| match assemble_rewind_squash(input) {
        SquashOutcome::Executed { summary, .. } => summary,
        other => panic!("expected squash, got {other:?}"),
    };
    let s1 = summarize(&input);
    diffs.reverse();
    input.file_diffs = diffs;
    assert_eq!(s1, summarize(&input), "summary must not depend on input order");

    let entry = |p: &str| s1.lines().filter(|l| l.contains("(Snapshot Diff)") && l.contains(&format!(" {p} "))).collect::<Vec<_>>();
    let a = entry("a.py");
    assert_eq!(a.len(), 1, "{s1}");
    assert!(a[0].contains("create a.py (+36/-22, pre_rev: absent -> post_rev: a3, 3 次变更"), "{}", a[0]);
    let b = entry("b.py");
    assert_eq!(b.len(), 1);
    assert!(b[0].contains("(+3/-3, pre_rev: bA -> post_rev: bA, 2 次变更"), "{}", b[0]);
    assert!(s1.contains("LAST_AFTER v3") && !s1.contains("FIRST_BEFORE"), "excerpt must span first before .. last after");

    let listed = s1.lines().filter(|l| l.starts_with("- 快照变更摘要")).count();
    assert_eq!(listed, SQUASH_MAX_FILE_ENTRIES);
    assert!(s1.contains("- 另有 12 个文件变更未逐条列出 (共 42 个文件)"), "{s1}");
    for l in s1.lines().filter(|l| l.starts_with("  diff: ")) {
        assert!(l.chars().count() <= 2 * SQUASH_EXCERPT_SIDE_CHARS + 40, "excerpt too long: {}", l.chars().count());
    }
    assert!(!s1.lines().any(|l| l.starts_with('#')), "no raw code lines may start a summary line");
    assert!(s1.chars().count() <= SQUASH_SUMMARY_MAX_CHARS + 64);
    assert!(s1.chars().count() < 20_000, "len={}", s1.chars().count());
}

#[test]
fn rewind_squash_hard_cap_keeps_notes() {
    let input = RewindSquashInput {
        features: HarnessFeatures { enable_rewind_squash: true, ..HarnessFeatures::default() },
        capabilities: RequestCapabilities::native_api(300),
        tx_start_checkpoint_id: Some(CheckpointId::new("ckpt-start")),
        tx_start_through_seq: 2,
        tx_start_native_ref: None,
        from_seq: 3,
        through_seq: 5,
        has_applied_file_writes: true,
        explicit_squash_requested: true,
        preflight_status: PreflightGateStatus::Passed,
        rationales: vec!["r".repeat(50_000)],
        file_diffs: vec![],
        window_messages: vec![{
            let mut m = make_assistant_msg(4, vec![Block::Text { text: "x".into() }], true);
            m.extracted_notes.push(NoteTag {
                kind: "progress".to_string(),
                task_key: Some("keep-me".to_string()),
                status: Some("active".to_string()),
                evidence_seq: None,
                evidence_status: None,
                content: "n".repeat(3_000),
            });
            m
        }],
    };
    let summary = match assemble_rewind_squash(&input) {
        SquashOutcome::Executed { summary, .. } => summary,
        other => panic!("expected squash, got {other:?}"),
    };
    assert!(summary.chars().count() <= SQUASH_SUMMARY_MAX_CHARS + 64, "len={}", summary.chars().count());
    assert!(summary.starts_with("已完成微事务 [#3~#5]:"));
    assert!(summary.contains("keep-me"), "notes must survive the hard cap");
}

#[test]
fn bridge_tier1_projects_only_current_progress_but_preserves_independent_notes() {
    let note = |id: &str, kind: &str, status: &str, pinned: bool| LedgerNoteEntry {
        id: id.into(),
        task_key: Some("task".into()),
        kind: kind.into(),
        status: Some(status.into()),
        is_pinned: pinned,
        evidence_seq: None,
        content: json!({
            "text": format!("body:{id}"), "status": if status == "active" { "in_progress" } else { status },
            "next_step": format!("next:{id}"), "evidence": [8]
        }).to_string(),
    };
    let render = |notes: &[LedgerNoteEntry]| {
        build_skeletal_tower(&SkeletalTowerInput {
            notes: notes.to_vec(),
            budget: TowerBudget::default(),
            core_ledger_summary: String::new(),
            pinned_items: vec![], hot_files: vec![], chapter_cards: vec![], messages: vec![],
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        }, &HarnessFeatures::default()).tier1_text
    };

    // Neither the random-looking IDs nor evidence numbers express append order.
    let mut notes = vec![
        note("bridge-ledger-z", "progress", "active", false),
        note("bridge-ledger-a", "progress", "active", false),
        note("bridge-ledger-m", "progress", "active", false),
    ];
    let text = render(&notes);
    assert_eq!(text.matches("status=active").count(), 1);
    assert!(text.contains("next:bridge-ledger-m"));
    assert!(!text.contains("next:bridge-ledger-z") && !text.contains("next:bridge-ledger-a"));

    notes[0].is_pinned = true;
    notes[0].evidence_seq = Some(90);
    notes.push(note("bridge-ledger-d", "decision", "active", false));
    notes.push(note("native-a", "constraint", "active", false));
    notes.push(note("native-b", "progress", "active", false));
    let mut other_task = note("bridge-ledger-b", "progress", "active", false);
    other_task.task_key = Some("other".into());
    notes.push(other_task);
    notes.push(note("bridge-ledger-x", "progress", "done", false));
    let text = render(&notes);
    assert!(text.contains("task=task status=done"));
    assert!(text.contains("task=other status=active") && text.contains("next:bridge-ledger-b"));
    assert!(text.contains("📌 [note:progress task=task status=historical evidence=#90]"));
    for id in ["bridge-ledger-z", "bridge-ledger-d"] {
        assert!(text.contains(&format!("body:{id}")));
        assert!(!text.contains(&format!("next:{id}")));
    }
    for id in ["native-a", "native-b"] {
        assert!(text.contains(&format!("next:{id}")));
    }
    assert!(!text.contains("body:bridge-ledger-m"));

    notes.push(note("bridge-ledger-t", "progress", "revoked", false));
    let text = render(&notes);
    assert!(!text.contains("status=done") && !text.contains("body:bridge-ledger-m"));
    notes.push(note("bridge-ledger-r", "progress", "active", false));
    let text = render(&notes);
    assert!(text.contains("next:bridge-ledger-r"));
    assert!(!text.contains("body:bridge-ledger-x"));
}

#[test]
fn closed_bridge_task_keeps_unpinned_decision_under_tier1_budget_pressure() {
    let note = |id: &str, task: &str, kind: &str, status: &str, body: &str| LedgerNoteEntry {
        id: format!("bridge-ledger-{id}"),
        task_key: Some(task.into()),
        kind: kind.into(),
        status: Some(status.into()),
        evidence_seq: None,
        is_pinned: false,
        content: json!({
            "text": body,
            "status": if status == "active" { "in_progress" } else { status },
        }).to_string(),
    };
    let decision = format!("Decision: 保留决策{}", "约".repeat(285));
    let active_body = "进".repeat(570);
    let tower = build_skeletal_tower(&SkeletalTowerInput {
        notes: vec![
            note("a", "closed", "decision", "active", &decision),
            note("e", "closed", "progress", "done", "finished"),
            note("b", "one", "progress", "active", &active_body),
            note("c", "two", "progress", "active", &active_body),
            note("d", "three", "progress", "active", &active_body),
        ],
        budget: TowerBudget::default(),
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        hot_files: vec![],
        chapter_cards: vec![],
        messages: vec![],
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    }, &HarnessFeatures::default());

    assert!(tower.tier1_text.contains(&decision), "closing a task must not demote its decision out of Tier 1");
}

#[test]
fn shorter_historical_decision_does_not_evict_current_bridge_step() {
    let note = |task: &str, kind: &str, status: &str, body: &str, step: &str, seq| LedgerNoteEntry {
        id: format!("bridge-ledger-{task}-{kind}"),
        task_key: Some(task.into()),
        kind: kind.into(),
        status: Some(status.into()),
        evidence_seq: seq,
        is_pinned: false,
        content: json!({
            "text": body, "next_step": step,
            "status": if status == "active" { "in_progress" } else { status },
        }).to_string(),
    };
    let active_body = "进".repeat(570);
    let historical_body = format!("Decision: 旧决定{}", "约".repeat(480));
    let old_step = "旧".repeat(380);
    let mut input = SkeletalTowerInput {
        notes: vec![
            note("closed", "decision", "active", &historical_body, &old_step, Some(20)),
            note("closed", "progress", "done", "finished", "", Some(40)),
            note("one", "progress", "active", &active_body, "one", Some(32)),
            note("two", "progress", "active", &active_body, "two", Some(31)),
            note("three", "progress", "active", &active_body, "CURRENT_STEP", Some(10)),
        ],
        budget: TowerBudget::default(),
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        hot_files: vec![],
        chapter_cards: vec![],
        messages: vec![],
        image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
    };
    let tower = build_skeletal_tower(&input, &HarnessFeatures::default());

    assert!(tower.tier1_text.contains("CURRENT_STEP"), "a newly affordable historical decision must not evict a current step");
    assert!(tower.tier1_tokens <= 2_000);

    // Now the same independent decision was admitted by the legacy pass. The three
    // full progress bodies plus that decision cannot fit; compact one body, not its step.
    input.notes[0] = note("closed", "decision", "active", &historical_body, "OBSOLETE_STEP", Some(20));
    let tower = build_skeletal_tower(&input, &HarnessFeatures::default());
    assert!(tower.tier1_text.contains(&historical_body));
    assert!(tower.tier1_text.contains("CURRENT_STEP"));
    assert!(!tower.tier1_text.contains("OBSOLETE_STEP"));
    assert_eq!(tower.tier1_text.matches("Progress details omitted").count(), 1);
    assert_eq!(tower.tier1_text.matches(&active_body).count(), 2);
    assert!(tower.tier1_tokens <= 2_000);

    // With a smaller budget, even an unabridged next step and the carried decision
    // cannot coexist. Keep what the legacy view admitted, still within the cap.
    input.notes = vec![
        note("closed", "decision", "active", &historical_body, "OBSOLETE_STEP", Some(20)),
        note("closed", "progress", "done", "finished", "", Some(40)),
        note("three", "progress", "active", &active_body, &format!("CURRENT_STEP{}", "步".repeat(200)), Some(10)),
    ];
    input.budget.tier1_tokens = 650;
    let tower = build_skeletal_tower(&input, &HarnessFeatures::default());
    assert!(tower.tier1_text.contains(&historical_body));
    assert!(!tower.tier1_text.contains("CURRENT_STEP"));
    assert!(tower.tier1_tokens <= 650);

}

#[test]
fn standing_rules_in_a_ledger_note_are_labelled_as_replaceable() {
    let render = |content: &str, tier1_tokens: u64| build_skeletal_tower(
        &SkeletalTowerInput {
            budget: TowerBudget { total_tokens: 4000, tier1_tokens, tier2_tokens: 500, tier3_tokens: 500 },
            core_ledger_summary: String::new(),
            pinned_items: vec![],
            notes: vec![LedgerNoteEntry {
                id: "bridge-ledger-one".into(), kind: "progress".into(), task_key: Some("queue".into()),
                status: Some("active".into()), content: content.into(), evidence_seq: Some(1), is_pinned: false,
            }],
            hot_files: vec![],
            chapter_cards: vec![],
            messages: vec![make_user_msg(1, vec![Block::Text { text: "处理工单".into() }])],
            image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
        },
        &HarnessFeatures::ultra_saver(),
    ).tier1_text;
    let rules = r#"{"task_id":"queue","standing":"User's 8 rules apply"}"#;
    let text = render(rules, 2000);
    let label = text.find(harness_context::STANDING_LABEL).expect("label");
    assert!(label < text.find("User's 8 rules apply").unwrap());
    assert!(!render(r#"{"task_id":"queue","text":"done"}"#, 2000).contains(harness_context::STANDING_LABEL));
    // A tight budget drops the label, never the note.
    let tight = render(rules, 60);
    assert!(tight.contains("User's 8 rules apply") && !tight.contains(harness_context::STANDING_LABEL));
}
