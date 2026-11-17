//! 预取效果闭环：把本轮注入的切片与主模型实际读取的行段对照，产出可离线回放的判定。
//! Prefetch outcome loop: compare this turn's injected slices with the main model's actual reads.
//!
//! 判定规则 / Verdict rules:
//! 1. 每个被预取的文件一个判定 / one verdict per prefetched file:
//!    - hit：本回合对该文件的所有读取行段都落在某个注入切片内；
//!      hit: every read of that file this turn lies inside one injected slice.
//!    - miss：至少一次读取越出所有切片；
//!      miss: at least one read falls outside every slice.
//!    - unused：本回合一次都没读该文件（含整回合没读任何文件）；
//!      unused: the file was never read this turn (also when nothing at all was read).
//! 2. 读了不在预取集合里的文件按文件记 miss_file；
//!    Reading a file outside the prefetch set is recorded as miss_file, one entry per file.
//! 3. 没有行号的整文件读取无法证明落在切片内，按越界（miss）处理，并在载荷里注明；
//!    A whole-file read carries no line numbers, so it cannot be proven inside a slice; it is
//!    treated as out-of-slice (miss) and flagged in the payload.
//! 4. 行段判定是保守的：只有 start 与 end 都给全、且 1 <= start <= end 的读取才可能命中；
//!    只给一端视为开放区间，一律按越界处理。
//!    Containment is conservative: only reads with both bounds and 1 <= start <= end can hit;
//!    a one-sided range is open-ended and counts as out-of-slice.
//! 5. outline_only 读取不读正文行，因此不参与统计。
//!    outline_only reads never load body lines and are ignored.
//! 6. 路径按 / 归一（Windows 反斜杠转正斜杠、去掉 ./ 前缀）后比对；
//!    不做工作区解析，避免误配到同名文件。
//!    Paths are normalized (\ -> /, strip ./) before matching; no workspace resolution is done.

use harness_types::PrefetchedSlice;
use serde::Serialize;
use serde_json::{json, Value};

/// 一次 read 工具调用观察到的目标；行号为 None 表示整文件读取。
/// One observed read-tool call; None line bounds mean a whole-file read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ObservedRead {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
}

impl ObservedRead {
    /// 整文件读取（未给行号）/ Whole-file read without line bounds.
    pub fn is_whole_file(&self) -> bool {
        self.start_line.is_none() || self.end_line.is_none()
    }
}

/// 从工具名与参数提取读文件请求；只认 read / h.read，忽略 outline_only 与缺 path 的调用。
/// Extract a read request from a tool name and its arguments; only read / h.read count.
pub fn read_tool_call(name: &str, args: &Value) -> Option<ObservedRead> {
    if !matches!(name, "read" | "h.read") {
        return None;
    }
    if args.get("outline_only").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let path = args.get("path")?.as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    let bound = |key: &str| {
        args.get(key)
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v >= 1)
    };
    Some(ObservedRead {
        path: path.to_owned(),
        start_line: bound("start"),
        end_line: bound("end"),
    })
}

/// 单文件判定 / Verdict for one prefetched file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Hit,
    Miss,
    Unused,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Unused => "unused",
        }
    }
}

/// 一个被预取文件的切片、实际读取与判定 / Slices, reads and verdict of one prefetched file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FileOutcome {
    pub path: String,
    pub slices: Vec<SliceSpan>,
    pub reads: Vec<ReadSpan>,
    pub whole_file_reads: usize,
    pub verdict: Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct SliceSpan {
    pub start_line: u32,
    pub end_line: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ReadSpan {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    /// 无行号的整文件读取 / Whole-file read without line bounds.
    pub whole_file: bool,
}

/// 读了预取集合之外的文件 / A file read outside the prefetch set.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MissFile {
    pub path: String,
    pub reads: Vec<ReadSpan>,
    pub whole_file_reads: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub hit: usize,
    pub miss: usize,
    pub unused: usize,
    pub miss_file: usize,
}

/// 一回合的完整判定报告 / Full outcome report for one turn.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct OutcomeReport {
    pub files: Vec<FileOutcome>,
    pub miss_files: Vec<MissFile>,
    pub counts: Counts,
    /// 本回合无行号整文件读取的次数 / Whole-file reads this turn.
    pub whole_file_reads: usize,
}

impl OutcomeReport {
    /// 事件载荷；runtime_bridge 在回合结束写入 event 表。
    /// Event payload written to the event table at turn end by runtime_bridge.
    pub fn payload(&self, input_id: &str, run_id: &str, turn_status: &str) -> Value {
        let mut notes = Vec::new();
        if self.whole_file_reads > 0 {
            notes.push("whole_file_read_counts_as_miss: reads without both start and end cannot be proven inside a slice");
        }
        json!({
            "input_id": input_id,
            "run_id": run_id,
            "turn_status": turn_status,
            "files": self.files,
            "miss_files": self.miss_files,
            "counts": self.counts,
            "whole_file_reads": self.whole_file_reads,
            "notes": notes,
        })
    }
}

/// 归一化路径以便比较 / Normalize a path for comparison.
fn path_key(path: &str) -> String {
    let mut key = path.trim().replace('\\', "/");
    while let Some(rest) = key.strip_prefix("./") {
        key = rest.to_owned();
    }
    key
}

/// 读取行段是否落在某个切片内 / Whether a read span lies inside one slice.
fn contained(read: &ObservedRead, slices: &[SliceSpan]) -> bool {
    let (Some(start), Some(end)) = (read.start_line, read.end_line) else {
        return false;
    };
    if start > end {
        return false;
    }
    slices
        .iter()
        .any(|s| s.start_line <= start && end <= s.end_line)
}

/// 对照注入切片与实际读取，产出判定报告；纯函数，不读写磁盘。
/// Classify injected slices against actual reads; pure function, no I/O.
pub fn classify(prefetched: &[PrefetchedSlice], reads: &[ObservedRead]) -> OutcomeReport {
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::BTreeMap<String, (String, Vec<SliceSpan>)> =
        std::collections::BTreeMap::new();
    for slice in prefetched {
        let key = path_key(&slice.path);
        let entry = groups.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (slice.path.clone(), Vec::new())
        });
        entry.1.push(SliceSpan {
            start_line: slice.start_line,
            end_line: slice.end_line,
        });
    }
    let mut report = OutcomeReport::default();
    let leftover: Vec<ObservedRead> = reads
        .iter()
        .filter(|r| !groups.contains_key(&path_key(&r.path)))
        .cloned()
        .collect();
    for key in &order {
        let (path, slices) = &groups[key];
        let file_reads: Vec<&ObservedRead> =
            reads.iter().filter(|r| path_key(&r.path) == *key).collect();
        let verdict = if file_reads.is_empty() {
            Verdict::Unused
        } else if file_reads.iter().all(|r| contained(r, slices)) {
            Verdict::Hit
        } else {
            Verdict::Miss
        };
        let whole_file_reads = file_reads.iter().filter(|r| r.is_whole_file()).count();
        match verdict {
            Verdict::Hit => report.counts.hit += 1,
            Verdict::Miss => report.counts.miss += 1,
            Verdict::Unused => report.counts.unused += 1,
        }
        report.files.push(FileOutcome {
            path: path.clone(),
            slices: slices.clone(),
            reads: file_reads.iter().map(|r| read_span(r)).collect(),
            whole_file_reads,
            verdict,
        });
    }
    // 预取集合之外的文件：按文件聚合，保持首次出现的顺序。
    // Files outside the prefetch set: one entry per file, first-seen order.
    let mut miss_order: Vec<String> = Vec::new();
    let mut miss_groups: std::collections::BTreeMap<String, Vec<ObservedRead>> =
        std::collections::BTreeMap::new();
    for read in leftover {
        let key = path_key(&read.path);
        if !miss_groups.contains_key(&key) {
            miss_order.push(key.clone());
        }
        miss_groups.entry(key).or_default().push(read);
    }
    for key in miss_order {
        let group = &miss_groups[&key];
        let whole_file_reads = group.iter().filter(|r| r.is_whole_file()).count();
        report.counts.miss_file += 1;
        report.miss_files.push(MissFile {
            path: group[0].path.clone(),
            reads: group.iter().map(read_span).collect(),
            whole_file_reads,
        });
    }
    report.whole_file_reads = report
        .files
        .iter()
        .map(|f| f.whole_file_reads)
        .chain(report.miss_files.iter().map(|f| f.whole_file_reads))
        .sum();
    report
}

fn read_span(read: &ObservedRead) -> ReadSpan {
    ReadSpan {
        start_line: read.start_line,
        end_line: read.end_line,
        whole_file: read.is_whole_file(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(path: &str, start_line: u32, end_line: u32) -> PrefetchedSlice {
        PrefetchedSlice {
            path: path.into(),
            start_line,
            end_line,
            rev_short: "abc".into(),
            verbatim_lines: String::new(),
            reason: "test".into(),
        }
    }

    fn read(path: &str, start: Option<u32>, end: Option<u32>) -> ObservedRead {
        ObservedRead {
            path: path.into(),
            start_line: start,
            end_line: end,
        }
    }

    #[test]
    fn read_inside_slice_is_hit() {
        let report = classify(
            &[slice("src/lib.rs", 10, 40)],
            &[read("src/lib.rs", Some(12), Some(20))],
        );
        assert_eq!(report.counts, Counts { hit: 1, miss: 0, unused: 0, miss_file: 0 });
        assert_eq!(report.files[0].verdict, Verdict::Hit);
        assert_eq!(report.files[0].reads.len(), 1);
        assert_eq!(report.whole_file_reads, 0);
    }

    #[test]
    fn read_partly_outside_slice_is_miss() {
        let report = classify(
            &[slice("src/lib.rs", 10, 40)],
            &[
                read("src/lib.rs", Some(12), Some(20)),
                read("src/lib.rs", Some(35), Some(50)),
            ],
        );
        assert_eq!(report.files[0].verdict, Verdict::Miss);
        assert_eq!(report.counts, Counts { hit: 0, miss: 1, unused: 0, miss_file: 0 });
    }

    #[test]
    fn read_spanning_two_adjacent_slices_is_miss() {
        // 相邻切片之间不被视为连续区域：跨切片读取无法证明整段已注入。
        // Adjacent slices are not merged: a read crossing the gap cannot be proven covered.
        let report = classify(
            &[slice("src/lib.rs", 10, 20), slice("src/lib.rs", 21, 30)],
            &[read("src/lib.rs", Some(15), Some(25))],
        );
        assert_eq!(report.files[0].verdict, Verdict::Miss);
    }

    #[test]
    fn unread_file_is_unused_and_still_counted() {
        let report = classify(
            &[slice("src/a.rs", 1, 10), slice("src/b.rs", 5, 9)],
            &[read("src/a.rs", Some(2), Some(3))],
        );
        assert_eq!(report.counts, Counts { hit: 1, miss: 0, unused: 1, miss_file: 0 });
        let b = report.files.iter().find(|f| f.path == "src/b.rs").unwrap();
        assert_eq!(b.verdict, Verdict::Unused);
        assert!(b.reads.is_empty());
    }

    #[test]
    fn no_reads_at_all_marks_every_file_unused() {
        let report = classify(&[slice("src/a.rs", 1, 10)], &[]);
        assert_eq!(report.counts, Counts { hit: 0, miss: 0, unused: 1, miss_file: 0 });
        assert_eq!(report.whole_file_reads, 0);
    }

    #[test]
    fn read_of_other_file_is_miss_file_per_file() {
        let report = classify(
            &[slice("src/a.rs", 1, 10)],
            &[
                read("src/a.rs", Some(2), Some(3)),
                read("src/other.rs", Some(1), Some(5)),
                read("src/other.rs", Some(8), Some(9)),
                read("src/third.rs", None, None),
            ],
        );
        assert_eq!(report.counts, Counts { hit: 1, miss: 0, unused: 0, miss_file: 2 });
        let other = report.miss_files.iter().find(|f| f.path == "src/other.rs").unwrap();
        assert_eq!(other.reads.len(), 2);
        assert_eq!(other.whole_file_reads, 0);
        let third = report.miss_files.iter().find(|f| f.path == "src/third.rs").unwrap();
        assert_eq!(third.whole_file_reads, 1);
        assert_eq!(report.whole_file_reads, 1);
    }

    #[test]
    fn whole_file_read_without_line_numbers_is_miss_and_flagged() {
        let report = classify(&[slice("src/a.rs", 1, 10)], &[read("src/a.rs", None, None)]);
        assert_eq!(report.files[0].verdict, Verdict::Miss);
        assert_eq!(report.files[0].whole_file_reads, 1);
        assert!(report.files[0].reads[0].whole_file);
        let payload = report.payload("inp_1", "run_1", "succeeded");
        assert_eq!(payload["whole_file_reads"], 1);
        assert!(payload["notes"][0].as_str().unwrap().contains("whole_file_read"));
    }

    #[test]
    fn one_sided_or_inverted_ranges_are_out_of_slice() {
        let slices = [slice("src/a.rs", 10, 40)];
        for (start, end) in [(Some(12), None), (None, Some(12)), (Some(30), Some(20)), (Some(0), Some(5))] {
            let report = classify(&slices, &[read("src/a.rs", start, end)]);
            assert_eq!(report.files[0].verdict, Verdict::Miss, "range {start:?}..{end:?} must be a miss");
        }
    }

    #[test]
    fn paths_are_normalized_before_matching() {
        let report = classify(
            &[slice("src\\lib.rs", 1, 10)],
            &[read(".\\src/lib.rs", Some(2), Some(4))],
        );
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].verdict, Verdict::Hit);
        assert!(report.miss_files.is_empty());
    }

    #[test]
    fn read_tool_call_accepts_read_and_h_read_variants() {
        assert_eq!(
            read_tool_call("read", &json!({"path":"a.rs","start":3,"end":8})),
            Some(read("a.rs", Some(3), Some(8)))
        );
        assert_eq!(
            read_tool_call("h.read", &json!({"path":"a.rs","start":3})),
            Some(read("a.rs", Some(3), None))
        );
        assert_eq!(
            read_tool_call("read", &json!({"path":"a.rs"})),
            Some(read("a.rs", None, None))
        );
        assert_eq!(read_tool_call("grep", &json!({"path":"a.rs"})), None);
        assert_eq!(read_tool_call("read", &json!({"start":1,"end":2})), None);
        assert_eq!(
            read_tool_call("read", &json!({"path":"a.rs","outline_only":true})),
            None,
            "outline reads never load body lines"
        );
    }

    #[test]
    fn payload_shape_is_stable_for_offline_stats() {
        let report = classify(
            &[slice("src/a.rs", 1, 10), slice("src/b.rs", 20, 30)],
            &[
                read("src/a.rs", Some(2), Some(3)),
                read("src/other.rs", Some(1), Some(2)),
            ],
        );
        let payload = report.payload("inp_9", "run_9", "succeeded");
        assert_eq!(payload["input_id"], "inp_9");
        assert_eq!(payload["run_id"], "run_9");
        assert_eq!(payload["turn_status"], "succeeded");
        assert_eq!(payload["counts"]["hit"], 1);
        assert_eq!(payload["counts"]["unused"], 1);
        assert_eq!(payload["counts"]["miss_file"], 1);
        assert_eq!(payload["files"][0]["slices"][0]["start_line"], 1);
        assert_eq!(payload["files"][0]["slices"][0]["end_line"], 10);
        assert_eq!(payload["files"][0]["reads"][0]["start_line"], 2);
        assert_eq!(payload["files"][0]["verdict"], "hit");
        assert_eq!(payload["miss_files"][0]["path"], "src/other.rs");
        assert_eq!(payload["notes"].as_array().unwrap().len(), 0);
    }
}
