//! W03 harness-context 黄金夹具与确定性契约测试。
//! W03 harness-context golden fixture and byte-determinism contract tests.

use std::collections::{BTreeMap, BTreeSet};

use harness_context::{
    assemble_rewind_squash, assemble_sandwich, build_skeletal_tower, dehydrate_long_code_blocks,
    evaluate_handoff, extract_notes_with_seqs, fold_expired_images, should_mark_tx_start,
    strip_historical_thinking, validate_rationale, ChapterCard, HandoffAction, HandoffReason,
    HotFileEntry, LedgerNoteEntry, PinnedItem, PreflightGateStatus, RewindSquashInput,
    SandwichInput, SkeletalTowerInput, SquashOutcome, SquashedFileDiff, TowerBudget,
    DEFAULT_IMAGE_TTL_TURNS,
};
use harness_types::backend::{BackendCommand, RequestCapabilities};
use harness_types::errors::RejectionCode;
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
fn golden_rationale_validation_and_thinking_stripping() {
    let on = HarnessFeatures {
        enable_rationale: true,
        ..HarnessFeatures::ultra_saver()
    };
    let off = HarnessFeatures {
        enable_rationale: false,
        ..HarnessFeatures::ultra_saver()
    };

    let err_missing = validate_rationale(None, &on).unwrap_err();
    assert_eq!(err_missing.code, RejectionCode::MissingRationale);

    let err_spaces = validate_rationale(Some("                    "), &on).unwrap_err();
    assert_eq!(err_spaces.code, RejectionCode::MissingRationale);

    assert!(validate_rationale(Some("定位到 parser.rs 边界溢出并已排除正则回溯方案"), &on).is_ok());
    assert!(validate_rationale(None, &off).is_ok());
    assert!(validate_rationale(Some("short"), &off).is_ok());

    let msgs = vec![make_assistant_msg(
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
        };

        // 纯函数确定性验证：连续执行两次，字节必须 100% 相同
        let out1 = assemble_sandwich(&input);
        let out2 = assemble_sandwich(&input);
        assert_eq!(out1.canonical_bytes, out2.canonical_bytes, "case={}", case.name);
        assert_eq!(out1.canonical_blob, out2.canonical_blob, "case={}", case.name);
        assert_eq!(out1.prefix_blob, out2.prefix_blob, "case={}", case.name);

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
