//! 本地确定性行段定位契约；临时工作区、无网络、无模型调用。
//! Local deterministic locate contracts; temp workspace, no network, no model call.
use std::path::Path;

use harness_runtime::prefetch_locate::{
    locate_in_workspace, terms, FALLBACK_HEAD_LINES, MAX_FILE_LINES, MAX_WINDOW_LINES,
};
use tempfile::TempDir;

pub(crate) fn write(dir: &TempDir, name: &str, content: &str) {
    std::fs::write(dir.path().join(name), content).unwrap();
}

fn numbered(total: usize, marker: &[(usize, &str)]) -> String {
    (1..=total)
        .map(|line| match marker.iter().find(|(at, _)| *at == line) {
            Some((_, text)) => format!("{text} // line {line}"),
            None => format!("let filler_{line} = {line};"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn contains(slices: &[harness_runtime::prefetch::SliceCoordinate], line: u32) -> bool {
    slices.iter().any(|s| s.start_line <= line && line <= s.end_line)
}

#[test]
fn target_line_past_200_is_prefetched_instead_of_leading_lines() {
    let dir = TempDir::new().unwrap();
    let content = numbered(600, &[(480, "fn settle_timeout_window(budget: u64) -> u64 {")]);
    write(&dir, "big.rs", &content);
    let (slices, diagnostics) = locate_in_workspace(
        Path::new(dir.path()),
        &["big.rs".to_owned()],
        "The settle_timeout_window helper drops the last tick; fix it in big.rs",
        "",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(slices.len(), 1);
    assert!(contains(&slices, 480), "slice must include the target line: {slices:?}");
    assert!(slices[0].start_line > 1, "must not fall back to the head: {slices:?}");
    assert!(slices[0].end_line < 600, "{slices:?}");
    assert!(slices[0].reason.contains("settle_timeout_window"), "{}", slices[0].reason);
}

#[test]
fn surrounding_lines_are_context_not_the_whole_file() {
    let dir = TempDir::new().unwrap();
    write(&dir, "anchors.rs", &numbered(400, &[(200, "struct LedgerAnchorIndex;")]));
    let (slices, _) =
        locate_in_workspace(Path::new(dir.path()), &["anchors.rs".to_owned()], "explain LedgerAnchorIndex", "");
    assert_eq!(slices.len(), 1);
    assert_eq!(slices[0].start_line, 160);
    assert_eq!(slices[0].end_line, 240);
}

#[test]
fn multiple_hits_merge_windows_and_stay_within_caps() {
    let dir = TempDir::new().unwrap();
    let content = numbered(
        2000,
        &[(100, "alpha_marker();"), (110, "beta_marker();"), (900, "delta_marker();"), (1500, "epsilon_marker();")],
    );
    write(&dir, "multi.rs", &content);
    let (slices, _) = locate_in_workspace(
        Path::new(dir.path()),
        &["multi.rs".to_owned()],
        "alpha_marker beta_marker delta_marker epsilon_marker all fail",
        "",
    );
    // 100 与 110 的窗口重叠，合并成一个 60..150 的切片 / Overlapping windows merge into 60..150.
    assert_eq!(slices.len(), 2, "{slices:?}");
    assert_eq!((slices[0].start_line, slices[0].end_line), (60, 150));
    assert_eq!((slices[1].start_line, slices[1].end_line), (860, 940));
    let used: u32 = slices.iter().map(|s| s.end_line - s.start_line + 1).sum();
    assert!(used <= MAX_FILE_LINES as u32, "per-file cap exceeded: {used}");
    assert!(slices.iter().all(|s| s.end_line - s.start_line < MAX_WINDOW_LINES as u32));
    // 超出单文件上限的后续命中不再切片 / Hits past the per-file cap are dropped.
    assert!(!contains(&slices, 1500), "{slices:?}");
    for pair in slices.windows(2) {
        assert!(pair[0].end_line < pair[1].start_line, "{slices:?}");
    }
}

#[test]
fn remaining_budget_truncates_a_later_window_around_its_match() {
    let dir = TempDir::new().unwrap();
    write(
        &dir,
        "budget.rs",
        &numbered(2000, &[(100, "first_marker();"), (300, "second_marker();"), (700, "third_marker();")]),
    );
    let (slices, _) = locate_in_workspace(
        Path::new(dir.path()),
        &["budget.rs".to_owned()],
        "first_marker second_marker third_marker",
        "",
    );
    assert_eq!(slices.len(), 3, "{slices:?}");
    let used: u32 = slices.iter().map(|s| s.end_line - s.start_line + 1).sum();
    assert_eq!(used, MAX_FILE_LINES as u32, "{slices:?}");
    // 剩余预算不足时围绕命中行截断，目标行必须留在切片内 / Truncation keeps the matched line.
    assert!(contains(&slices, 700), "{slices:?}");
    assert!(slices[2].end_line - slices[2].start_line + 1 < 81, "{slices:?}");
}

#[test]
fn dense_hit_cluster_splits_into_bounded_contiguous_windows() {
    let dir = TempDir::new().unwrap();
    let markers: Vec<(usize, &str)> = (200..=300).step_by(5).map(|l| (l, "dense_marker();")).collect();
    write(&dir, "dense.rs", &numbered(600, &markers));
    let (slices, _) =
        locate_in_workspace(Path::new(dir.path()), &["dense.rs".to_owned()], "dense_marker reports wrong totals", "");
    assert!(slices.len() >= 2, "{slices:?}");
    for slice in &slices {
        assert!(slice.end_line - slice.start_line < MAX_WINDOW_LINES as u32, "{slice:?}");
    }
    for pair in slices.windows(2) {
        assert_eq!(pair[0].end_line + 1, pair[1].start_line, "{slices:?}");
    }
    assert!(contains(&slices, 200) && contains(&slices, 300));
}

#[test]
fn no_hit_falls_back_to_whole_small_file_or_head_of_big_file() {
    let dir = TempDir::new().unwrap();
    write(&dir, "small.rs", &numbered(12, &[]));
    write(&dir, "large.rs", &numbered(500, &[]));
    let (small, _) = locate_in_workspace(
        Path::new(dir.path()),
        &["small.rs".to_owned()],
        "随便说点什么",
        "goal: keep investigating",
    );
    assert_eq!(small.len(), 1);
    assert_eq!((small[0].start_line, small[0].end_line), (1, 12));
    assert!(small[0].reason.contains("whole small file"), "{}", small[0].reason);
    let (large, _) = locate_in_workspace(
        Path::new(dir.path()),
        &["large.rs".to_owned()],
        "随便说点什么",
        "goal: keep investigating",
    );
    assert_eq!(large.len(), 1);
    assert_eq!((large[0].start_line, large[0].end_line as usize), (1, FALLBACK_HEAD_LINES));
    assert!(large[0].reason.contains("head of file"), "{}", large[0].reason);
}

#[test]
fn ledger_anchor_match_becomes_a_slice_center() {
    let dir = TempDir::new().unwrap();
    write(&dir, "limiter.rs", &numbered(400, &[(260, "fn rate_limiter_reset(window: u64) {}")]));
    let user = "为什么还是超时？";
    let ledger = "- [progress] 排查 rate_limiter_reset：权限等待期间未暂停超时计数";
    let (slices, _) = locate_in_workspace(Path::new(dir.path()), &["limiter.rs".to_owned()], user, ledger);
    assert_eq!(slices.len(), 1);
    assert!(contains(&slices, 260), "{slices:?}");
    assert!(slices[0].reason.contains("ledger anchor"), "{}", slices[0].reason);
}

#[test]
fn quoted_error_string_and_path_terms_are_used() {
    let dir = TempDir::new().unwrap();
    write(&dir, "errors.rs", &numbered(300, &[(150, "const E: &str = \"STALE_REVISION: anchor drifted\";")]));
    let (slices, _) = locate_in_workspace(
        Path::new(dir.path()),
        &["errors.rs".to_owned()],
        "I keep getting \"anchor drifted\" after editing errors.rs",
        "",
    );
    assert!(contains(&slices, 150), "{slices:?}");
    let extracted = terms("fix runtime_bridge.rs: fix \"apply_effort_tool_call\"", "");
    let texts: Vec<&str> = extracted.iter().map(|t| t.text.as_str()).collect();
    assert!(texts.contains(&"runtime_bridge.rs"), "{texts:?}");
    assert!(texts.contains(&"apply_effort_tool_call"), "{texts:?}");
    assert!(!texts.contains(&"fix"), "generic words must not become terms: {texts:?}");
}

#[test]
fn unknown_and_empty_candidates_are_skipped_with_diagnostics() {
    let dir = TempDir::new().unwrap();
    write(&dir, "known.rs", &numbered(20, &[(10, "known_marker();")]));
    write(&dir, "empty.rs", "");
    let (slices, diagnostics) = locate_in_workspace(
        Path::new(dir.path()),
        &["missing.rs".to_owned(), "empty.rs".to_owned(), "known.rs".to_owned()],
        "known_marker",
        "",
    );
    assert_eq!(slices.len(), 1);
    assert_eq!(slices[0].path, "known.rs");
    assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
}

/// 回归（8787 测试 B）：文件名词干在每行注释里都出现时，只出现一次的目标函数名必须先拿到窗口。
/// Regression: a file-name stem in every comment line must not starve the once-only identifier.
#[test]
fn rare_identifier_beats_dense_file_stem() {
    let dir = TempDir::new().unwrap();
    let content = (1..=600)
        .map(|line| {
            if line == 480 {
                "fn settle_timeout_window(budget: u64) -> u64 { budget - 1 } // scheduler".to_owned()
            } else {
                format!("// filler line {line}: scheduler bookkeeping")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    write(&dir, "scheduler.rs", &content);
    let (slices, _) = locate_in_workspace(
        Path::new(dir.path()),
        &["scheduler.rs".to_owned()],
        "scheduler.rs 里 settle_timeout_window 有个差一错误，帮我找出来",
        "",
    );
    assert!(contains(&slices, 480), "{slices:?}");
    assert!(slices[0].start_line <= 470 && slices[0].end_line >= 490, "rare hit first with context: {slices:?}");
    assert!(slices[0].reason.contains("settle_timeout_window"), "{}", slices[0].reason);
    let used: u32 = slices.iter().map(|s| s.end_line - s.start_line + 1).sum();
    assert!(used <= MAX_FILE_LINES as u32, "{slices:?}");
}

#[test]
fn prefetch_locate_matches_lines_with_non_ascii_text_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let content = "// 中文注释: 初始化 SessionActor 配置\nfn init_sessionactor() {}\n";
    std::fs::write(dir.path().join("cn.rs"), content).unwrap();
    let (slices, _) = locate_in_workspace(dir.path(), &["cn.rs".to_owned()], "sessionactor", "");
    assert_eq!(slices.len(), 1, "{slices:?}");
    assert_eq!(slices[0].start_line, 1);
    assert_eq!(slices[0].reason, "local match: sessionactor");
}
