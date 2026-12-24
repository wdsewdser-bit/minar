//! What a squash keeps of an exploration.

use std::collections::BTreeSet;

use harness_context::{
    assemble_rewind_squash, build_skeletal_tower, should_mark_tx_start, PreflightGateStatus, RewindSquashInput,
    SkeletalTowerInput, SquashOutcome, SquashedFileDiff, TowerBudget, DEFAULT_IMAGE_TTL_TURNS,
    SQUASH_EXCERPT_SIDE_CHARS, SQUASH_MAX_FILE_ENTRIES, SQUASH_SUMMARY_MAX_CHARS,
};
use harness_types::backend::{BackendCommand, RequestCapabilities};
use harness_types::features::HarnessFeatures;
use harness_types::ids::{CallId, CheckpointId, MessageId};
use harness_types::message::{Block, Message, NoteTag, Provenance, Role};
use serde::Deserialize;
use serde_json::json;

use crate::support::{make_assistant_msg, make_user_msg};

const FIXTURE_REWIND: &str = include_str!("../fixtures/rewind_squash_cases.json");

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
            make_assistant_msg(
                3,
                vec![prose("intermediate prose"), tool(3, Some("field rationale"), "ignored argument")],
                true,
            ),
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
    for excluded in
        ["before transaction", "after transaction", "ignored argument", "intermediate prose", "assistant fallback"]
    {
        assert!(!summary.contains(excluded), "unexpected content: {excluded}");
    }

    input.rationales.clear();
    assert!(summarize(&input).contains("(Rationale): field rationale；argument rationale\n"));
    input.window_messages.retain(|msg| msg.seq != 3 && msg.seq != 4);
    assert!(summarize(&input).contains("(Rationale): assistant fallback\n"));
}

#[test]
fn a_squash_runs_only_when_the_fixture_allows_it() {
    let ckpt = CheckpointId("ckpt_3".to_string());
    assert_eq!(should_mark_tx_start(1500, 1000, None, Some(&ckpt)), None);
    assert_eq!(should_mark_tx_start(1501, 1000, None, Some(&ckpt)), Some(ckpt.clone()));
    assert_eq!(should_mark_tx_start(3000, 1000, Some(&ckpt), Some(&ckpt)), None);

    let fixture: RewindFixtureFile = serde_json::from_str(FIXTURE_REWIND).expect("parse rewind fixture");
    let window_messages = vec![
        make_user_msg(10, vec![Block::Text { text: "old msg".to_string() }]),
        make_assistant_msg(
            12,
            vec![
                Block::Reasoning { text: "old think".to_string(), signature: None },
                Block::Text { text: "ckpt msg".to_string() },
            ],
            true,
        ),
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
            "claude_unavailable" => {
                RequestCapabilities { rewind_available: false, ..RequestCapabilities::claude_subscription() }
            }
            "agy" => RequestCapabilities::agy_cli(),
            other => panic!("unknown backend: {}", other),
        };
        let preflight_status = match case.preflight.as_str() {
            "not_run" => PreflightGateStatus::NotRun,
            "passed" => PreflightGateStatus::Passed,
            "failed" => PreflightGateStatus::Failed { diagnostics: vec!["error[E0308]: mismatched types".to_string()] },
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
        input2.file_diffs = vec![diff_b, diff_a]; // the order of the diffs must not change the bytes

        let out1 = assemble_rewind_squash(&input1);
        let out2 = assemble_rewind_squash(&input2);
        assert_eq!(out1, out2, "case={} must be order-independent", case.name);

        match (case.expected_outcome.as_str(), out1) {
            ("skipped_disabled", SquashOutcome::SkippedDisabled) => {}
            ("rejected", SquashOutcome::Rejected(err)) => {
                assert_eq!(Some(err.code.code_name().to_string()), case.expected_rejection_code, "case={}", case.name);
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
            ("executed_with_native_ref", SquashOutcome::Executed { command, .. }) => match command {
                BackendCommand::RewindTo { backend_checkpoint_ref, .. } => {
                    assert_eq!(backend_checkpoint_ref.as_deref(), Some("native-uuid-12"));
                }
                other => panic!("unexpected command: {:?}", other),
            },
            (expected, actual) => {
                panic!("case={}: expected {}, got {:?}", case.name, expected, actual);
            }
        }
    }
}

#[test]
fn a_squash_keeps_pins_the_last_request_notes_and_tool_pairs() {
    let ckpt = CheckpointId("ckpt_12".to_string());

    // The range (12, 15] keeps the pinned message and the last request; notes are collected, and everything
    // after 15 stays.
    let mut pinned_user_14 = make_user_msg(14, vec![Block::Text { text: "按方案 A 修改并保留接口".to_string() }]);
    pinned_user_14.is_pinned = true;

    let mut assistant_15 = make_assistant_msg(15, vec![Block::Text { text: "已完成修改".to_string() }], true);
    assistant_15.extracted_notes.push(NoteTag {
        kind: "progress".to_string(),
        task_key: Some("fix-api".to_string()),
        status: Some("active".to_string()),
        evidence_seq: Some(15),
        evidence_status: None,
        content: "接口已对齐，待补测试".to_string(),
    });

    let msg_16_after = make_user_msg(16, vec![Block::Text { text: "顺便跑一下单元测试".to_string() }]);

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

    // A start between a call (12) and its result (13) moves forward, so that they stay together.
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
                        Block::ToolUse { call_id, .. } => {
                            uses.insert(call_id.0.clone());
                        }
                        Block::ToolResult { call_id, .. } => {
                            results.insert(call_id.0.clone());
                        }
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
fn a_squash_pairs_tool_calls_across_its_boundary() {
    // The end falls between call c1 (15) and its result (16).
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
fn towers_and_squashes_of_no_one_or_only_pinned_messages() {
    let features = HarnessFeatures::ultra_saver();
    // 1. No budget: tiers 2 and 3 are empty.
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

    // 2. A single message: the tower and the squash both keep it.
    let single_msg = make_user_msg(
        1,
        vec![Block::Text { text: "只有这一条用户输入消息内容较长用于检查单条边界".to_string() }],
    );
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
                    .filter(|m| m.seq == 1
                        && m.role == Role::User
                        && !m.blocks.iter().any(|b| matches!(b, Block::SystemSquash { .. })))
                    .count(),
                1
            );
        }
        other => panic!("unexpected single-msg rewind outcome: {:?}", other),
    }

    // 3. Everything pinned: the tower keeps all and says that it is over its budget; the squash keeps all.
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
    assert!(
        all_pinned_tower.rendered_text.contains("第一条核心约束不可丢弃")
            && all_pinned_tower.rendered_text.contains("第二条核心结论不可丢弃")
    );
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
fn rewind_squash_summary_merges_rewrites_and_caps_size() {
    let long = |tag: &str| format!("# {tag} heading\n{}", "x = 1  # comment line\n".repeat(300));
    let excerpt = |b: &str, a: &str| format!("--- snapshot before\n{}\n+++ snapshot after\n{}", b, a);
    let diff = |path: &str, op: &str, pre: &str, post: &str, add: u32, rm: u32, ex: String| SquashedFileDiff {
        path: path.into(),
        operation: op.into(),
        pre_rev_short: pre.into(),
        post_rev_short: post.into(),
        lines_added: add,
        lines_removed: rm,
        unified_diff_excerpt: ex,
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
        diffs.push(diff(
            &format!("many/f{i:02}.rs"),
            "replace",
            &format!("p{i}"),
            &format!("q{i}"),
            1,
            1,
            excerpt(&long("old"), &long("new")),
        ));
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

    let entry = |p: &str| {
        s1.lines().filter(|l| l.contains("(Snapshot Diff)") && l.contains(&format!(" {p} "))).collect::<Vec<_>>()
    };
    let a = entry("a.py");
    assert_eq!(a.len(), 1, "{s1}");
    assert!(a[0].contains("create a.py (+36/-22, pre_rev: absent -> post_rev: a3, 3 次变更"), "{}", a[0]);
    let b = entry("b.py");
    assert_eq!(b.len(), 1);
    assert!(b[0].contains("(+3/-3, pre_rev: bA -> post_rev: bA, 2 次变更"), "{}", b[0]);
    assert!(
        s1.contains("LAST_AFTER v3") && !s1.contains("FIRST_BEFORE"),
        "excerpt must span first before .. last after"
    );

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
