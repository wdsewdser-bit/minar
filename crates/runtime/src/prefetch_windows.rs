//! Runtime-owned source evidence for agent prefetch, separate from model-authored findings.
use super::{SliceCoordinate, MAX_FILE_BYTES, MAX_OUTPUT_BYTES};
use harness_tools::files::{read_file, resolve_workspace_path, ReadOptions};
use harness_types::PrefetchedSlice;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

const CONTEXT_LINES: u32 = 12;
const MAX_FILE_LINES: usize = 200;
const MAX_TOTAL_LINES: usize = 400;
const MAX_CITATIONS: usize = 128;

struct Source {
    path: String,
    revision: String,
    lines: Vec<String>,
    spans: Vec<(u32, u32)>,
}

/// Read each file once, validate before padding (read_file itself clamps invalid bounds),
/// and use the very same snapshot for the note and outcome. No model-authored source is trusted.
pub(super) fn materialize(
    root: PathBuf,
    coords: Vec<SliceCoordinate>,
) -> (Vec<PrefetchedSlice>, Vec<String>) {
    let mut sources: BTreeMap<String, Source> = BTreeMap::new();
    let mut diagnostics = Vec::new();
    if coords.len() > MAX_CITATIONS {
        diagnostics.push("source window budget: citation limit reached".into());
    }
    for c in coords.into_iter().take(MAX_CITATIONS) {
        let rejected = |why: &str| {
            format!(
                "citation rejected: {}:{}-{} ({why})",
                c.path, c.start_line, c.end_line
            )
        };
        if c.path.len() > 512 || c.start_line == 0 || c.end_line < c.start_line {
            diagnostics.push(rejected("invalid coordinates"));
            continue;
        }
        let Ok(wp) = resolve_workspace_path(&root, &c.path) else {
            diagnostics.push(rejected("outside workspace or unsafe path"));
            continue;
        };
        if !sources.contains_key(&wp.key) {
            let readable =
                std::fs::metadata(&wp.abs).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES);
            if !readable {
                diagnostics.push(rejected("missing, non-file or oversized source"));
                continue;
            }
            let Ok(read) = read_file(&root, &c.path, ReadOptions::default()) else {
                diagnostics.push(rejected("source read failed"));
                continue;
            };
            if read.bytes > MAX_FILE_BYTES {
                diagnostics.push(rejected("oversized source"));
                continue;
            }
            sources.insert(
                wp.key.clone(),
                Source {
                    path: read.path,
                    revision: read.rev_short,
                    lines: read
                        .content
                        .split_inclusive('\n')
                        .map(str::to_owned)
                        .collect(),
                    spans: Vec::new(),
                },
            );
        }
        let src = sources.get_mut(&wp.key).expect("source inserted");
        if c.end_line as usize > src.lines.len() {
            diagnostics.push(rejected("line outside source"));
            continue;
        }
        src.spans.push((
            c.start_line.saturating_sub(CONTEXT_LINES).max(1),
            c.end_line
                .saturating_add(CONTEXT_LINES)
                .min(src.lines.len() as u32),
        ));
    }
    let mut slices = Vec::new();
    let mut total_lines = 0;
    let mut remaining_bytes = MAX_OUTPUT_BYTES;
    for src in sources.values_mut() {
        // Reserve narrow/precise citations before broad overview references so a broad
        // 1..479 citation cannot consume the budget for the actual hit at line 480.
        src.spans.sort_by_key(|&(start, end)| end - start);
        let mut selected = BTreeSet::new();
        for &(start, end) in &src.spans {
            let mut limited = false;
            for n in start..=end {
                if selected.contains(&n) {
                    continue;
                }
                if selected.len() >= MAX_FILE_LINES || total_lines >= MAX_TOTAL_LINES {
                    limited = true;
                    break;
                }
                let cost = src.lines[n as usize - 1].len() + n.to_string().len() + 2;
                if cost > remaining_bytes {
                    limited = true;
                    break;
                }
                remaining_bytes -= cost;
                total_lines += 1;
                selected.insert(n);
            }
            if limited {
                diagnostics.push(format!("source window budget: {}:{start}-{end} truncated; only emitted ranges are covered", src.path));
            }
        }
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for n in selected {
            match ranges.last_mut() {
                Some((_, end)) if n == *end + 1 => *end = n,
                _ => ranges.push((n, n)),
            }
        }
        for (start, end) in ranges {
            slices.push(PrefetchedSlice {
                path: src.path.clone(),
                start_line: start,
                end_line: end,
                rev_short: src.revision.clone(),
                verbatim_lines: src.lines[start as usize - 1..end as usize].concat(),
                reason: "runtime source window around subagent citation".into(),
            });
        }
    }
    (slices, diagnostics)
}

pub(super) fn format_local_note(windows:&[PrefetchedSlice])->String {
    let note=format_note("无子代理；仅本地精确定位，不包含模型推断。",false,windows,false);
    note.replace("只读子代理已完成本轮调查","本地精确定位已完成").replace("## 子代理推断 / 子代理判断（模型输出，非事实；与原文矛盾时以原文为准）","## 来源说明（本轮作答前提前定位，非上一轮信息）")
}

pub(super) fn format_note(
    conclusion: &str,
    timed_out: bool,
    windows: &[PrefetchedSlice],
    rejected: bool,
) -> String {
    let status = if timed_out {
        "只读子代理达到时间上限，以下调查未完成"
    } else {
        "只读子代理已完成本轮调查"
    };
    let findings = if rejected {
        "部分引用未通过源码校验，未附带未经核实的子代理判断；以下仅列出成功读取的源码窗口。"
    } else {
        conclusion
    };
    let mut note = format!(
        "Harness 预取调查通告（{status}，主会话保持原模型不变）

## 子代理推断 / 子代理判断（模型输出，非事实；与原文矛盾时以原文为准）
{findings}

## Harness 源码原文窗口（运行时核实的磁盘原文；本轮之前提前查好，非上一轮）
"
    );
    for w in windows {
        note.push_str(&format!(
            "
{}:{}-{}（由 Harness 运行时从磁盘读取的原文，行号准确，覆盖 {}–{} 行；修订 {}）
",
            w.path, w.start_line, w.end_line, w.start_line, w.end_line, w.rev_short
        ));
        for (i, line) in w.verbatim_lines.split_inclusive('\n').enumerate() {
            note.push_str(&format!("{}: {}", w.start_line as usize + i, line));
        }
        if !note.ends_with('\n') {
            note.push('\n');
        }
    }
    note.push_str(
        "
操作说明：已覆盖的行段无需再次读取，需要窗口以外的内容时再读。",
    );
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    fn coord(path: &str, start: u32, end: u32) -> SliceCoordinate {
        SliceCoordinate {
            path: path.into(),
            start_line: start,
            end_line: end,
            reason: String::new(),
        }
    }
    fn source(dir: &tempfile::TempDir, name: &str, count: usize) {
        std::fs::write(
            dir.path().join(name),
            (1..=count)
                .map(|n| format!("line {n}\r\n"))
                .collect::<String>(),
        )
        .unwrap();
    }
    #[test]
    fn wrong_child_inference_remains_visibly_separate_from_disk() {
        let dir=tempfile::tempdir().unwrap();std::fs::write(dir.path().join("worker.py"),"def dispatch():\n    raise RuntimeError('boom')\n").unwrap();
        let (w,_)=materialize(dir.path().into(),vec![coord("worker.py",2,2)]);
        let note=format_note("worker.py:2 判断：捕获并吞掉异常，没有崩溃",false,&w,false);
        assert!(note.contains("子代理推断"));assert!(note.contains("非事实"));assert!(note.contains("2:     raise RuntimeError"));assert!(note.contains("运行时核实的磁盘原文"));assert!(note.contains("与原文矛盾时以原文为准"));
        let local=format_local_note(&w);assert!(local.contains("无子代理"));assert!(!local.contains("## 子代理推断"));assert!(local.contains("非上一轮"));
    }
    #[test]
    fn windows_are_verbatim_numbered_padded_and_merged() {
        let dir = tempfile::tempdir().unwrap();
        source(&dir, "scheduler.rs", 600);
        let (w, d) = materialize(
            dir.path().into(),
            vec![
                coord("scheduler.rs", 480, 480),
                coord("scheduler.rs", 485, 490),
            ],
        );
        assert!(d.is_empty());
        assert_eq!(w.len(), 1);
        assert_eq!((w[0].start_line, w[0].end_line), (468, 502));
        assert_eq!(
            w[0].verbatim_lines,
            (468..=502)
                .map(|n| format!("line {n}\r\n"))
                .collect::<String>()
        );
        let note = format_note("scheduler.rs:480 判断", false, &w, false);
        assert!(note.contains("480: line 480\r\n"));
        assert!(note.contains("覆盖 468–502 行"));
        assert!(note.ends_with("操作说明：已覆盖的行段无需再次读取，需要窗口以外的内容时再读。"));
        assert!(!note.contains("reasoning") && !note.contains("思考"));
    }
    #[test]
    fn window_limits_preserve_precise_hits_and_bound_total_lines() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            source(&dir, name, 600);
        }
        let (w, d) = materialize(
            dir.path().into(),
            vec![
                coord("a.rs", 1, 479),
                coord("a.rs", 480, 480),
                coord("a.rs", 481, 600),
                coord("b.rs", 1, 600),
                coord("c.rs", 1, 600),
            ],
        );
        assert!(!d.is_empty());
        assert!(w
            .iter()
            .any(|s| s.path == "a.rs" && s.start_line <= 468 && s.end_line >= 492));
        let mut counts = BTreeMap::new();
        for s in &w {
            *counts.entry(&s.path).or_insert(0) += (s.end_line - s.start_line + 1) as usize;
        }
        assert!(counts.values().all(|n| *n <= MAX_FILE_LINES));
        assert_eq!(counts.values().sum::<usize>(), MAX_TOTAL_LINES);
    }
    #[test]
    fn invalid_citations_never_clamp_to_a_real_line() {
        let dir = tempfile::tempdir().unwrap();
        source(&dir, "short.rs", 3);
        std::fs::write(dir.path().join("empty.rs"), "").unwrap();
        let (w, d) = materialize(
            dir.path().into(),
            vec![
                coord("short.rs", 4, 4),
                coord("short.rs", 2, 4),
                coord("short.rs", 0, 1),
                coord("short.rs", 3, 2),
                coord("missing.rs", 1, 1),
                coord("../outside.rs", 1, 1),
                coord("empty.rs", 1, 1),
            ],
        );
        assert!(w.is_empty());
        assert_eq!(d.len(), 7);
        assert!(d.iter().all(|s| s.starts_with("citation rejected:")));
        let (w, d) = materialize(
            dir.path().into(),
            vec![coord("short.rs", 1, 1), coord("missing.rs", 1, 1)],
        );
        assert_eq!((w[0].start_line, w[0].end_line), (1, 3));
        assert!(
            !format_note("missing.rs:1 FAKE SOURCE", false, &w, !d.is_empty())
                .contains("FAKE SOURCE")
        );
    }
    #[test]
    fn oversized_lines_are_not_partially_emitted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("wide.rs"), "x".repeat(MAX_OUTPUT_BYTES + 1)).unwrap();
        let (w, d) = materialize(dir.path().into(), vec![coord("wide.rs", 1, 1)]);
        assert!(w.is_empty());
        assert!(!d.is_empty());
    }
}
