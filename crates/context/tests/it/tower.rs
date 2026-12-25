//! The memory tower that a new window starts with.

use harness_context::{
    build_skeletal_tower, dehydrate_long_code_blocks, ChapterCard, HandoffAction, HandoffReason, HotFileEntry,
    LedgerNoteEntry, PinnedItem, SkeletalTowerInput, TowerBudget, DEFAULT_IMAGE_TTL_TURNS,
};
use harness_types::backend::RequestCapabilities;
use harness_types::features::{ContextLimits, HarnessFeatures};
use harness_types::ids::{CallId, DeviceId, MessageId};
use harness_types::message::{BlobRef, Block, Message, NoteTag, Provenance, Role};
use serde::Deserialize;
use serde_json::json;

use crate::support::{evaluate_handoff, make_assistant_msg, make_user_msg};

const FIXTURE_TOWER: &str = include_str!("../fixtures/skeletal_tower_cases.json");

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

#[test]
fn handoff_and_tower_budget_follow_the_fixture() {
    let fixture: TowerFixtureFile = serde_json::from_str(FIXTURE_TOWER).expect("parse tower fixture");

    for b in fixture.budget_scaling_cases {
        let tb = TowerBudget::for_effective_limit(b.effective_limit);
        assert_eq!(tb.total_tokens, b.expected_total);
        assert_eq!(tb.tier1_tokens, b.expected_t1);
        assert_eq!(tb.tier2_tokens, b.expected_t2);
        assert_eq!(tb.tier3_tokens, b.expected_t3);
    }

    for case in fixture.handoff_cases {
        let features =
            HarnessFeatures { enable_skeletal_handoff: case.enable_skeletal_handoff, ..HarnessFeatures::ultra_saver() };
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
fn a_tower_keeps_pins_shortens_code_and_never_varies() {
    let long_code = (1..=18).map(|i| format!("let x{} = {};", i, i)).collect::<Vec<_>>().join("\n");
    let short_code = (1..=5).map(|i| format!("let y{} = {};", i, i)).collect::<Vec<_>>().join("\n");
    let assistant_body = format!("长代码块：\n```rust\n{}\n```\n短代码块：\n```rust\n{}\n```", long_code, short_code);
    let dehydrated = dehydrate_long_code_blocks(&assistant_body, 18);
    assert!(dehydrated.contains("[代码片段已归档 -> #18]"));
    assert!(dehydrated.contains("let y5 = 5;"));
    assert!(!dehydrated.contains("let x18 = 18;"));

    let img_blob = BlobRef::from_bytes(b"img-data", "image/png");
    let messages = vec![
        make_user_msg(
            1,
            vec![
                Block::Text { text: "请看截图".to_string() },
                Block::Image { blob: img_blob.clone(), alt_text: Some("panic 堆栈截图".to_string()) },
            ],
        ),
        make_assistant_msg(
            2,
            vec![
                Block::Reasoning { text: "should be stripped".to_string(), signature: None },
                Block::ToolUse {
                    call_id: CallId("c1".to_string()),
                    name: "edit".to_string(),
                    input: json!({"path": "src/main.rs"}),
                    rationale: Some("修复边界条件".to_string()),
                },
                Block::Text { text: assistant_body },
            ],
            true,
        ),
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

    // A tier 1 budget that is too small on purpose: pins stay.
    let tower_input = SkeletalTowerInput {
        budget: TowerBudget { total_tokens: 15_000, tier1_tokens: 40, tier2_tokens: 3_000, tier3_tokens: 10_000 },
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

    let disabled = HarnessFeatures { enable_skeletal_handoff: false, ..HarnessFeatures::ultra_saver() };
    let t_off = build_skeletal_tower(&tower_input, &disabled);
    assert!(!t_off.enabled);
    assert!(t_off.rendered_text.is_empty());
}

#[test]
fn a_tower_keeps_an_unbroken_tail_the_last_request_and_notes_within_its_budget() {
    use harness_context::estimate_tokens;

    // 1. Tier 3 is an unbroken tail and always holds the last request, cut between characters.
    let long_err = "错误详情".repeat(80);
    let msgs_a = vec![
        make_user_msg(78, vec![Block::Text { text: "很早的消息78".to_string() }]),
        make_assistant_msg(79, vec![Block::Text { text: "很早的回复79".to_string() }], true),
        make_user_msg(80, vec![Block::Text { text: format!("最后一轮指令：{}", long_err) }]),
        make_assistant_msg(81, vec![Block::Text { text: "收到，正在处理。".to_string() }], true),
    ];
    let input_a = SkeletalTowerInput {
        budget: TowerBudget { total_tokens: 500, tier1_tokens: 60, tier2_tokens: 60, tier3_tokens: 120 },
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

    // 2. A pinned message is neither shortened nor dropped, and it appears once.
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
        budget: TowerBudget { total_tokens: 15_000, tier1_tokens: 2_000, tier2_tokens: 3_000, tier3_tokens: 45 },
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

    // 3. Tier 1 takes open tasks first, then the newest evidence; summaries and the whole tower are capped.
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
        budget: TowerBudget { total_tokens: 1_200, tier1_tokens: 400, tier2_tokens: 400, tier3_tokens: 400 },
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

    // Without the huge summaries: open tasks come first.
    let mut input_c2 = input_c;
    input_c2.core_ledger_summary = String::new();
    let t_c2 = build_skeletal_tower(&input_c2, &HarnessFeatures::ultra_saver());
    assert!(t_c2.tier1_text.contains("未闭合的当前关键任务"));
    assert!(t_c2.tier1_tokens <= 400);
    assert_eq!(estimate_tokens(&t_c2.tier1_text), t_c2.tier1_tokens);
}

#[test]
fn a_fence_indented_by_eight_spaces_does_not_close_a_code_block() {
    let mut lines =
        vec!["代码示例如下：".to_string(), "```rust".to_string(), "fn demo() {".to_string(), "        ```".to_string()];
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
fn only_the_body_lines_of_a_quoted_code_block_count() {
    // In a quote or a `10.` list item the closing fence carries the prefix of its container: it is no body line.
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
fn tier_3_keeps_the_last_request_and_leaves_no_hole() {
    // 1. Too small for the request (80) and the reply after it (81): the reply goes, and of the request its
    //    prefix and the beginning stay within the budget.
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
    assert!(
        t_1.tier3_text.contains("[#80 USER] 请修复"),
        "必须保留完整 [#80 USER] 前缀及至少一部分正文: {}",
        t_1.tier3_text
    );
    assert!(!t_1.tier3_text.contains("[#81 ASSISTANT]"), "预算不够时应先驱逐 lu_idx 之后的 #81");
    assert!(t_1.chapter_compression_candidate_seqs.contains(&81));

    // 2. No hole: 82 would fit, but 81 before it does not.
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
    assert!(
        !t_2.tier3_text.contains("[#82 ASSISTANT]"),
        "不得跳过被淘汰的 #81 而保留更后面的 #82 造成二次跳孔: {}",
        t_2.tier3_text
    );
    assert!(!t_2.tier3_text.contains("[#81 ASSISTANT]"));
    assert_eq!(t_2.chapter_compression_candidate_seqs, vec![81, 82]);
}

#[test]
fn chapter_card_compression_is_deterministic_capped_and_preserves_quotes() {
    use harness_context::compress_messages_to_chapter_card;

    let make_msg = |seq: u64, role: Role, text: &str, pinned: bool| Message {
        id: MessageId(format!("cc-{seq}")),
        seq,
        role,
        blocks: vec![Block::Text { text: text.to_string() }],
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

    let card_crlf =
        compress_messages_to_chapter_card("chap-1", &msgs_crlf, &[1, 2, 3]).expect("chapter card should be produced");
    let card_lf =
        compress_messages_to_chapter_card("chap-1", &msgs_lf, &[1, 2, 3]).expect("chapter card should be produced");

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
    let long: Vec<_> =
        (20..30).map(|seq| make_msg(seq, Role::User, &format!("要求{seq}：{}", "细节".repeat(80)), false)).collect();
    let card = compress_messages_to_chapter_card("long", &long, &(20..30).collect::<Vec<_>>()).unwrap();
    assert!(card.user_quotes.last().unwrap().starts_with("#29 要求29"));
    assert!(!card.user_quotes.iter().any(|q| q.starts_with("#20 ")));
    assert!(card.user_quotes.iter().map(|q| harness_context::estimate_tokens(q)).sum::<u64>() <= 350);
}

#[test]
fn a_new_window_keeps_words_not_placeholders() {
    let tool = |seq, rationale: Option<&str>| {
        make_assistant_msg(
            seq,
            vec![Block::ToolUse {
                call_id: CallId::new(format!("call-{seq}")),
                name: "run_code".into(),
                input: json!({}),
                rationale: rationale.map(str::to_owned),
            }],
            true,
        )
    };
    let notice = |seq, payload: serde_json::Value| {
        let mut msg =
            make_user_msg(seq, vec![Block::Text { text: format!("<task-notification>\n{}", "x".repeat(4_000)) }]);
        msg.source = Provenance::CoreSynthetic;
        msg.native_items.push(harness_types::NativeItem {
            backend: "harness".into(),
            kind: "job_notification".into(),
            payload,
        });
        msg
    };
    let card = |id: &str, seq, quotes: &[&str]| ChapterCard {
        id: id.into(),
        start_seq: seq,
        end_seq: seq + 5,
        title: "旧标题".into(),
        user_quotes: quotes.iter().map(|q| q.to_string()).collect(),
        outcome_summary: "旧步骤摘要".into(),
        token_count: 350,
    };
    let input = SkeletalTowerInput {
        budget: TowerBudget::default(),
        core_ledger_summary: String::new(),
        pinned_items: vec![],
        notes: vec![],
        hot_files: (0..30)
            .map(|i| HotFileEntry {
                path_display: format!("f{i}"),
                rev_short: "r".into(),
                last_touched_seq: i,
                is_pinned: false,
            })
            .collect(),
        chapter_cards: vec![
            card("a", 1, &["#2 先别合并"]),
            card("c", 1, &["#2 先别合并，\n等我说"]),
            card("b", 10, &[]),
            card("d", 20, &["继续"]),
            card("e", 30, &["继续"]),
        ],
        messages: vec![
            make_user_msg(20, vec![Block::Text { text: "按方案做".into() }]),
            tool(21, None),
            tool(22, Some("  ")),
            tool(23, Some("改重叠判断")),
            notice(
                24,
                json!({"job_kind":"run_code","status":"failed","command":"cargo test\n-p a","summary":"{\"ok\":false}","error":"exit 1"}),
            ),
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
    assert_eq!(
        lines,
        [
            "[#20 USER] 按方案做",
            "[#23 ASSISTANT] [已执行 #23: run_code (改重叠判断) -> 查详情调 h.history({seq:23})]",
            "[#24 NOTICE] run_code failed: cargo test (exit 1)",
            "[#25 NOTICE] 子代理 a 成功：第一行 · 子代理 b 失败：超时",
            "[#26 NOTICE] <task-notification>",
            "[#27 ASSISTANT] 已完成",
        ]
    );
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
        })
        .to_string(),
    };
    let render = |notes: &[LedgerNoteEntry]| {
        build_skeletal_tower(
            &SkeletalTowerInput {
                notes: notes.to_vec(),
                budget: TowerBudget::default(),
                core_ledger_summary: String::new(),
                pinned_items: vec![],
                hot_files: vec![],
                chapter_cards: vec![],
                messages: vec![],
                image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            },
            &HarnessFeatures::default(),
        )
        .tier1_text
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
        })
        .to_string(),
    };
    let decision = format!("Decision: 保留决策{}", "约".repeat(285));
    let active_body = "进".repeat(570);
    let tower = build_skeletal_tower(
        &SkeletalTowerInput {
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
        },
        &HarnessFeatures::default(),
    );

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
        })
        .to_string(),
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

    assert!(
        tower.tier1_text.contains("CURRENT_STEP"),
        "a newly affordable historical decision must not evict a current step"
    );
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
    let render = |content: &str, tier1_tokens: u64| {
        build_skeletal_tower(
            &SkeletalTowerInput {
                budget: TowerBudget { total_tokens: 4000, tier1_tokens, tier2_tokens: 500, tier3_tokens: 500 },
                core_ledger_summary: String::new(),
                pinned_items: vec![],
                notes: vec![LedgerNoteEntry {
                    id: "bridge-ledger-one".into(),
                    kind: "progress".into(),
                    task_key: Some("queue".into()),
                    status: Some("active".into()),
                    content: content.into(),
                    evidence_seq: Some(1),
                    is_pinned: false,
                }],
                hot_files: vec![],
                chapter_cards: vec![],
                messages: vec![make_user_msg(1, vec![Block::Text { text: "处理工单".into() }])],
                image_ttl_turns: DEFAULT_IMAGE_TTL_TURNS,
            },
            &HarnessFeatures::ultra_saver(),
        )
        .tier1_text
    };
    let rules = r#"{"task_id":"queue","standing":"User's 8 rules apply"}"#;
    let text = render(rules, 2000);
    let label = text.find(harness_context::STANDING_LABEL).expect("label");
    assert!(label < text.find("User's 8 rules apply").unwrap());
    assert!(!render(r#"{"task_id":"queue","text":"done"}"#, 2000).contains(harness_context::STANDING_LABEL));
    // A tight budget drops the label, never the note.
    let tight = render(rules, 60);
    assert!(tight.contains("User's 8 rules apply") && !tight.contains(harness_context::STANDING_LABEL));
}
