//! W04 黄金契约测试：ToolGateway、h.read/grep/edit/write、BLAKE3 快照回滚、
//! 乐观并发 STALE_REVISION、外部修改防覆盖、以及批次级双层静默预检门禁。
//! W04 Golden Contract Tests: ToolGateway, h.read/grep/edit/write, BLAKE3 snapshot rollback,
//! optimistic concurrency STALE_REVISION, external-edit preservation, and two-tier preflight gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use harness_store::{Store, StoreConfig};
use harness_tools::files::atomic_write_bytes_cas;
use harness_tools::{
    classify_node_output, classify_rustfmt_output, compute_blake3, detect_rust_edition,
    resolve_workspace_path, run_command_with_timeout, run_preflight_gate, safe_cli_path_arg,
    glob_workspace_with_cancel, grep_workspace_with_cancel, read_file_with_cancel, BatchOptions,
    CancelToken, ChangeJournal, ChangeOperation, ChangePhase, CommandExecOutcome,
    DefaultPreflightChecker, EditHunk, GlobOptions, GrepOptions, PreflightChecker,
    PreflightDiagnostic, PreflightStatus, ReadOptions, SyntaxPreflightChecker, SyntaxToolOutcome,
    SyntaxToolRunner, SystemSyntaxToolRunner, TierCheckResult, ToolGateway, ToolsError,
    TouchedFile, UnavailableSyntaxToolRunner, WriteOptions,
};
use harness_types::{HarnessFeatures, RejectionCode, RevertMode};
use serde_json::json;
use tempfile::TempDir;

/// 测试夹具脚手架：在临时目录内构造独立 store 根与工作区根，绝不写仓库外部路径。
/// Test fixture harness: builds isolated store root and workspace root inside TempDir.
struct TestFixture {
    _tmp: TempDir,
    store_root: PathBuf,
    workspace_root: PathBuf,
}

impl TestFixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let store_root = tmp.path().join("store");
        let workspace_root = tmp.path().join("workspace");
        fs::create_dir_all(&store_root).expect("create store dir");
        fs::create_dir_all(workspace_root.join("src/nested")).expect("create src/nested");
        fs::create_dir_all(workspace_root.join("target")).expect("create target dir");

        Self {
            _tmp: tmp,
            store_root,
            workspace_root,
        }
    }

    fn seed_file(&self, rel: &str, content: &[u8]) {
        let full = self.workspace_root.join(rel);
        if let Some(p) = full.parent() {
            fs::create_dir_all(p).expect("mkdir parent");
        }
        fs::write(full, content).expect("seed file");
    }

    fn read_disk(&self, rel: &str) -> Vec<u8> {
        fs::read(self.workspace_root.join(rel)).expect("read disk file")
    }

    fn open_store(&self) -> Store {
        Store::open(StoreConfig::new(&self.store_root)).expect("open store")
    }
}

/// 可注入的假双层预检器（不执行真实 cargo 进程）/ Injectable mock two-tier preflight checker.
struct FakePreflightChecker {
    tier1_result: TierCheckResult,
    tier2_result: TierCheckResult,
    tier1_calls: AtomicUsize,
    tier2_calls: AtomicUsize,
    seen_touched_batches: Mutex<Vec<Vec<String>>>,
}

impl FakePreflightChecker {
    fn new(tier1_result: TierCheckResult, tier2_result: TierCheckResult) -> Self {
        Self {
            tier1_result,
            tier2_result,
            tier1_calls: AtomicUsize::new(0),
            tier2_calls: AtomicUsize::new(0),
            seen_touched_batches: Mutex::new(Vec::new()),
        }
    }

    fn tier1_count(&self) -> usize {
        self.tier1_calls.load(Ordering::SeqCst)
    }

    fn tier2_count(&self) -> usize {
        self.tier2_calls.load(Ordering::SeqCst)
    }

    fn batches(&self) -> Vec<Vec<String>> {
        self.seen_touched_batches.lock().unwrap().clone()
    }
}

impl PreflightChecker for FakePreflightChecker {
    fn check_tier1(&self, _workspace_root: &Path, touched_files: &[TouchedFile]) -> TierCheckResult {
        self.tier1_calls.fetch_add(1, Ordering::SeqCst);
        let paths = touched_files
            .iter()
            .map(|f| f.path_display.clone())
            .collect();
        self.seen_touched_batches.lock().unwrap().push(paths);
        self.tier1_result.clone()
    }

    fn check_tier2(
        &self,
        _workspace_root: &Path,
        _touched_files: &[TouchedFile],
        _timeout: Duration,
    ) -> TierCheckResult {
        self.tier2_calls.fetch_add(1, Ordering::SeqCst);
        self.tier2_result.clone()
    }
}

#[test]
fn read_returns_blake3_digest_slice_and_outline() {
    let fx = TestFixture::new();
    let src = "pub struct Widget {\n    pub id: u64,\n}\n\npub fn make_widget(id: u64) -> Widget {\n    Widget { id }\n}\n";
    fx.seed_file("src/lib.rs", src.as_bytes());
    let (expected_full, expected_short) = compute_blake3(src.as_bytes());

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

    let res = gw
        .read(
            "src/lib.rs",
            ReadOptions {
                start: Some(5),
                end: Some(7),
                outline_only: false,
            },
        )
        .expect("read slice");
    assert_eq!(res.blake3, expected_full);
    assert_eq!(res.rev_short, expected_short);
    assert_eq!(res.rev_short.len(), 8);
    assert_eq!(res.start_line, 5);
    assert_eq!(res.end_line, 7);
    assert_eq!(res.total_lines, 7);
    assert_eq!(
        res.numbered_content,
        "5: pub fn make_widget(id: u64) -> Widget {\n6:     Widget { id }\n7: }"
    );

    // 验证统一 JSON 分发接口（h.read 与 read 别名）/ Verify JSON call_tool dispatch.
    let json_res = gw
        .call_tool(
            "h.read",
            json!({ "path": "src/lib.rs", "outline_only": true }),
        )
        .expect("call_tool h.read outline");
    assert_eq!(json_res["rev_short"], expected_short);
    let outline = json_res["outline"].as_array().expect("outline array");
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0]["line"], 1);
    assert_eq!(outline[1]["line"], 5);
}

#[test]
fn large_log_slice_and_explicit_grep_keep_digest_and_report_skips() {
    let fx = TestFixture::new();
    let mut log = b"needle\r\n".to_vec();
    log.extend(b"x\n".repeat(1_100_000));
    fx.seed_file("large.log", &log);
    fx.seed_file("second.log", b"other\n");
    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let slice = gw.read("large.log", ReadOptions {start: Some(1), end: Some(1), ..Default::default()}).unwrap();
    assert_eq!(slice.content, "needle\r\n");
    assert_eq!(slice.total_lines, 1_100_001);
    assert_eq!(slice.blake3, compute_blake3(&log).0);
    let eof = gw.read("second.log", ReadOptions {start: Some(999), ..Default::default()}).unwrap_err();
    assert!(eof.to_string().contains("past EOF"));
    let recursive = gw.grep("needle", GrepOptions::default()).unwrap();
    assert!(recursive.matches.is_empty());
    assert_eq!(recursive.skipped[0].path, "large.log");
    let direct = gw.grep("needle", GrepOptions {path: Some("large.log".into()), context_lines: 1, ..Default::default()}).unwrap();
    assert_eq!(direct.returned_count, 1);
    assert_eq!(direct.matches[0].rev_short, slice.rev_short);
    assert_eq!(direct.matches[0].after[0].text, "x");
    assert!(direct.skipped.is_empty());
    let glob = harness_tools::files::glob_workspace(&fx.workspace_root, "*.log", harness_tools::files::GlobOptions { max_files: Some(1), ..Default::default() }).unwrap();
    assert_eq!(serde_json::to_value(glob).unwrap(), json!({"files":["large.log"],"returned_count":1,"truncated":true}));
}

#[test]
fn grep_matches_regex_glob_and_skips_ignored_and_binary() {
    let fx = TestFixture::new();
    fx.seed_file(
        "src/lib.rs",
        b"pub fn alpha() {}\npub fn beta_item() {}\n// tail\n",
    );
    fx.seed_file(".gitignore", b"src/gitignored.rs\n");
    fx.seed_file("src/nested/mod.rs", b"pub fn gamma_item() {}\n");
    fx.seed_file("src/gitignored.rs", b"pub fn ignored_by_gitignore_item() {}\n");
    fx.seed_file("target/generated.rs", b"pub fn ignored_target() {}\n");
    fx.seed_file("src/binary.bin", b"pub fn fake_bin\0\xff\xfe");

    let store = fx.open_store();
    let gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

    let res = gw
        .grep(
            r"pub fn \w+_item",
            GrepOptions {
                path: None,
                glob: Some("src/**/*.rs".to_owned()),
                context_lines: 1,
                max_matches: Some(10),
                ..Default::default()
            },
        )
        .expect("grep workspace");

    assert_eq!(res.returned_count, 2);
    assert!(!res.truncated);
    assert_eq!(res.matches[0].path, "src/lib.rs");
    assert_eq!(res.matches[0].line, 2);
    assert_eq!(res.matches[0].before.len(), 1);
    assert_eq!(res.matches[0].after.len(), 1);
    assert_eq!(res.matches[1].path, "src/nested/mod.rs");
    assert_eq!(res.matches[1].line, 1);

    // 验证 max_matches 截断标记 / Verify max_matches truncation flag.
    let truncated_res = gw
        .grep(
            r"pub fn",
            GrepOptions {
                max_matches: Some(1),
                ..Default::default()
            },
        )
        .expect("grep truncated");
    assert_eq!(truncated_res.returned_count, 1);
    assert!(truncated_res.truncated);
}

/// One minified file used to put its whole line, megabytes of it, into the model's context.
#[test]
fn a_direct_grep_cuts_overlong_lines_around_the_hit_and_scripts_still_get_them_whole() {
    let fx = TestFixture::new();
    let line = format!("{}needle{}", "中".repeat(300_000), "b".repeat(900_000));
    fx.seed_file(
        "bundle.min.js",
        format!("short needle\n{line}\ntail\n").as_bytes(),
    );
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::default(),
    );

    let direct = gw
        .call_tool("grep", json!({ "pattern": "needle", "context_lines": 1 }))
        .unwrap();
    assert_eq!(direct["returned_count"], 2);
    assert_eq!(direct["matches"][0]["text"], "short needle");
    let hit = direct["matches"][1]["text"].as_str().unwrap();
    assert!(
        hit.contains("中needleb") && hit.chars().count() < 2_100,
        "{}",
        hit.chars().count()
    );
    // Both notes are exact: what is left plus what was cut is the line.
    let cut = |s: &str| {
        s.trim_matches(|c| c == '[' || c == ']')
            .split(' ')
            .next()
            .unwrap()
            .parse::<usize>()
            .unwrap()
    };
    let (left, rest) = hit.split_once(']').unwrap();
    let (kept, right) = rest.rsplit_once('[').unwrap();
    assert!(left.ends_with("chars cut") && right.ends_with("chars cut]"));
    assert_eq!(
        cut(left) + kept.chars().count() + cut(right),
        line.chars().count()
    );
    // The same line as context of the first hit has no position to centre on; it keeps its start.
    let context = direct["matches"][0]["after"][0]["text"].as_str().unwrap();
    assert!(context.starts_with("中中") && context.chars().count() < 2_100);

    let scripted = gw
        .call_tool("h.grep", json!({ "pattern": "needle" }))
        .unwrap();
    assert_eq!(
        scripted["matches"][1]["text"].as_str().unwrap().len(),
        line.len()
    );
}

#[test]
fn write_new_file_with_blank_expected_rev_creates_and_blank_on_existing_is_rejected() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::balanced());
    let _ = gw.bootstrap_session().expect("bootstrap session");
    let created = gw
        .write("fresh.txt", "hello\n", WriteOptions { expected_rev: Some(String::new()), force: false })
        .expect("blank expected_rev creates new file");
    assert_eq!(created.operation, ChangeOperation::Create);
    assert_eq!(fx.read_disk("fresh.txt"), b"hello\n");
    let err = gw
        .write("fresh.txt", "bye\n", WriteOptions { expected_rev: Some("  ".into()), force: false })
        .expect_err("blank expected_rev must not blind-overwrite existing file");
    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("fresh.txt"), b"hello\n");
}

#[test]
fn edit_and_write_persist_two_phase_blake3_snapshot_and_similar_diff() {
    let fx = TestFixture::new();
    let original = "fn value() -> i32 {\n    10\n}\n";
    fx.seed_file("src/lib.rs", original.as_bytes());

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::balanced());
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");
    let _ = (ws_id, sess_id);

    let read_res = gw.read("src/lib.rs", ReadOptions::default()).expect("read");
    let edit_res = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk {
                start: 1,
                end: 3,
                old_anchor: "    10".to_owned(),
                new_text: "    42".to_owned(),
            }],
            &read_res.rev_short,
        )
        .expect("edit with valid rev");

    assert_eq!(edit_res.operation, ChangeOperation::Replace);
    assert_eq!(edit_res.before_rev_short.as_deref(), Some(read_res.rev_short.as_str()));
    assert!(edit_res.unified_diff.contains("--- a/src/lib.rs"));
    assert!(edit_res.unified_diff.contains("+++ b/src/lib.rs"));
    assert!(edit_res.unified_diff.contains("-    10"));
    assert!(edit_res.unified_diff.contains("+    42"));

    // 验证写前快照真实持久化进 harness-store，且字节 100% 相同。
    // Verify pre-write snapshot was persisted in harness-store and matches original bytes verbatim.
    let before_hash = edit_res.before_blake3.as_deref().expect("before_blake3");
    let stored_before = gw
        .journal()
        .load_snapshot_bytes(before_hash)
        .expect("load blob")
        .expect("blob exists");
    assert_eq!(stored_before, original.as_bytes());
    assert_eq!(fx.read_disk("src/lib.rs"), b"fn value() -> i32 {\n    42\n}\n");

    // 验证 SQLite file_change 审计表同步写入 / Verify file_change table recorded via harness-store.
    let cp_count: i64 = store
        .read_with(|conn| {
            let count = conn.query_row(
                "SELECT COUNT(*) FROM file_change WHERE path_display = 'src/lib.rs' AND phase = 'applied'",
                [],
                |r| r.get(0),
            )?;
            Ok(count)
        })
        .expect("query file_change");
    assert_eq!(cp_count, 1);

    // 验证 h.write 新建文件与带 expected_rev 覆盖 / Verify h.write create & CAS replace.
    let created = gw
        .write("src/new_mod.rs", "pub fn hi() {}\n", WriteOptions::default())
        .expect("write new file");
    assert_eq!(created.operation, ChangeOperation::Create);
    assert!(created.before_rev_short.is_none());
    assert_eq!(fx.read_disk("src/new_mod.rs"), b"pub fn hi() {}\n");

    let replaced = gw
        .write(
            "src/new_mod.rs",
            "pub fn hi() -> i32 { 1 }\n",
            WriteOptions {
                expected_rev: Some(created.after_rev_short),
                force: false,
            },
        )
        .expect("write replace with CAS rev");
    assert_eq!(replaced.operation, ChangeOperation::Replace);
    assert!(replaced.unified_diff.contains("+pub fn hi() -> i32 { 1 }"));
}

#[test]
fn stale_revision_rejects_edit_and_write_preserving_external_modification() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"line1\nline2\nline3\n");

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

    let r = gw.read("src/lib.rs", ReadOptions::default()).expect("initial read");

    // 模拟外部进程修改文件 / Simulate external process modifying the file on disk.
    let external_bytes = b"line1\nexternal_change\nline3\n";
    fx.seed_file("src/lib.rs", external_bytes);
    let (ext_full, ext_short) = compute_blake3(external_bytes);

    let err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk {
                start: 1,
                end: 3,
                old_anchor: "line2".to_owned(),
                new_text: "model_change".to_owned(),
            }],
            &r.rev_short,
        )
        .expect_err("stale revision on edit must fail");

    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    let detail = err.rejection_detail().expect("rejection detail");
    assert_eq!(detail["actual_rev_short"], ext_short);
    assert_eq!(detail["actual_blake3"], ext_full);
    assert!(detail["slice"]["numbered_lines"]
        .as_str()
        .unwrap()
        .contains("2: external_change"));
    // 绝不覆盖外部修改 / External modification must remain untouched.
    assert_eq!(fx.read_disk("src/lib.rs"), external_bytes);

    // h.write 带旧 rev 或不带 expected_rev/force 同样拒绝 STALE_REVISION，禁止覆盖。
    // h.write with stale expected_rev or missing expected_rev/force also rejects STALE_REVISION.
    let write_err_stale = gw
        .write(
            "src/lib.rs",
            "overwrite attempt",
            WriteOptions {
                expected_rev: Some(r.rev_short.clone()),
                force: false,
            },
        )
        .expect_err("stale write must fail");
    assert_eq!(
        write_err_stale.rejection_code(),
        Some(RejectionCode::StaleRevision)
    );
    assert_eq!(fx.read_disk("src/lib.rs"), external_bytes);

    let write_err_blind = gw
        .write("src/lib.rs", "blind overwrite", WriteOptions::default())
        .expect_err("blind overwrite of existing file must fail");
    assert_eq!(
        write_err_blind.rejection_code(),
        Some(RejectionCode::StaleRevision)
    );
    assert_eq!(fx.read_disk("src/lib.rs"), external_bytes);
}

#[test]
fn anchor_mismatch_rejects_ambiguous_or_out_of_range_without_fuzzy_patch() {
    let fx = TestFixture::new();
    fx.seed_file(
        "src/lib.rs",
        b"fn a() {\n    return 1;\n}\nfn b() {\n    return 1;\n}\nfn c() {\n    unique_target();\n}\n",
    );

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    let rev = gw.read("src/lib.rs", ReadOptions::default()).unwrap().rev_short;

    // 1) 行号区间 [1, 6] 内出现两次 "return 1;" -> ANCHOR_MISMATCH
    let amb_err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk {
                start: 1,
                end: 6,
                old_anchor: "return 1;".to_owned(),
                new_text: "return 2;".to_owned(),
            }],
            &rev,
        )
        .expect_err("ambiguous anchor must fail");
    assert_eq!(amb_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    assert_eq!(amb_err.rejection_detail().unwrap()["match_count"], 2);

    // 2) 区间 [7, 9] 内没有 "return 1;"，全文却有两处 -> 不重定位，ANCHOR_MISMATCH
    let miss_err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk {
                start: 7,
                end: 9,
                old_anchor: "return 1;".to_owned(),
                new_text: "return 3;".to_owned(),
            }],
            &rev,
        )
        .expect_err("out-of-range anchor that is ambiguous file-wide must fail");
    assert_eq!(miss_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    assert_eq!(miss_err.rejection_detail().unwrap()["match_count"], 0);

    // 3) 目标在第 8 行，调用方传 [1, 3]，但锚点全文唯一 -> 精确重定位（非模糊匹配）
    gw.edit(
        "src/lib.rs",
        vec![EditHunk {
            start: 1,
            end: 3,
            old_anchor: "unique_target();".to_owned(),
            new_text: "other();".to_owned(),
        }],
        &rev,
    )
    .expect("out-of-range anchor unique in whole file is relocated");
    let after = std::fs::read_to_string(fx.workspace_root.join("src/lib.rs")).unwrap();
    assert!(after.contains("    other();\n") && !after.contains("unique_target"));
}

#[test]
fn cross_file_batch_preflight_runs_once_at_commit_and_respects_feature_toggle() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.rs", b"pub fn a() -> i32 { 1 }\n");
    fx.seed_file("src/b.rs", b"pub fn b() -> i32 { 2 }\n");

    let checker = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Passed,
        TierCheckResult::Passed,
    ));
    let store = fx.open_store();
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, store, features, checker.clone());

    let outcome = gw
        .execute_batch(BatchOptions::with_two_tier(), |batch| {
            let ra = batch.read("src/a.rs", ReadOptions::default())?;
            let rb = batch.read("src/b.rs", ReadOptions::default())?;
            batch.edit(
                "src/a.rs",
                vec![EditHunk {
                    start: 1,
                    end: 1,
                    old_anchor: "1".to_owned(),
                    new_text: "10".to_owned(),
                }],
                &ra.rev_short,
            )?;
            // 批次中途尚未运行预检 / Preflight must NOT run mid-batch.
            assert_eq!(checker.tier1_count(), 0);
            assert_eq!(checker.tier2_count(), 0);

            batch.edit(
                "src/b.rs",
                vec![EditHunk {
                    start: 1,
                    end: 1,
                    old_anchor: "{ 2 }".to_owned(),
                    new_text: "{ 20 }".to_owned(),
                }],
                &rb.rev_short,
            )?;
            batch.write("src/c.rs", "pub fn c() -> i32 { 30 }\n", WriteOptions::default())?;
            Ok(())
        })
        .expect("cross-file batch preflight passes");

    assert_eq!(checker.tier1_count(), 1);
    assert_eq!(checker.tier2_count(), 1);
    assert_eq!(
        checker.batches(),
        vec![vec![
            "src/a.rs".to_owned(),
            "src/b.rs".to_owned(),
            "src/c.rs".to_owned()
        ]]
    );
    let pf = outcome.report.preflight.expect("preflight outcome present");
    assert_eq!(pf.status, PreflightStatus::Passed);
    assert!(outcome.report.squash_allowed);
    assert_eq!(outcome.report.rejection_code, None);
    assert!(outcome.report.diagnostics.is_empty());

    // 验证 HarnessFeatures 开关关闭（vanilla_classic）时完全跳过预检，即使注入失败检查器也不拦截。
    // Verify disabling enable_silent_preflight (vanilla_classic) skips preflight completely.
    let failing_checker = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 1,
                path: Some("src/a.rs".to_owned()),
                line: Some(1),
                message: "should not run".to_owned(),
            }],
        },
        TierCheckResult::Passed,
    ));
    let mut gw_off = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::vanilla_classic(),
        failing_checker.clone(),
    );
    let off_outcome = gw_off
        .execute_batch(BatchOptions::with_two_tier(), |batch| {
            let ra = batch.read("src/a.rs", ReadOptions::default())?;
            batch.edit(
                "src/a.rs",
                vec![EditHunk {
                    start: 1,
                    end: 1,
                    old_anchor: "10".to_owned(),
                    new_text: "11".to_owned(),
                }],
                &ra.rev_short,
            )?;
            Ok(())
        })
        .expect("vanilla_classic skips preflight");
    assert_eq!(failing_checker.tier1_count(), 0);
    assert!(off_outcome.report.preflight.is_none());
    assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 { 11 }\n");
}

#[test]
fn batch_preflight_failure_keeps_writes_disallows_squash_and_reports_diagnostics() {
    let fx = TestFixture::new();
    let orig_a = b"pub fn a() -> i32 {\n    1\n}\n";
    let orig_b = b"pub fn b() -> i32 {\n    2\n}\n";

    // 场景 A：内置 DefaultPreflightChecker Tier 1 检出未闭合括号 -> 按 SPEC 1.8/4.4 保留写入落地，
    // 返回 PREFLIGHT_FAILED_NO_SQUASH + squash_allowed=false + 报错行，供下一轮修复。
    // Case A: Built-in Tier 1 detects unclosed brace -> writes stay on disk per SPEC 1.8/4.4,
    // returns PREFLIGHT_FAILED_NO_SQUASH + squash_allowed=false + diagnostics.
    {
        fx.seed_file("src/a.rs", orig_a);
        fx.seed_file("src/b.rs", orig_b);
        let features = HarnessFeatures {
            enable_silent_preflight: true,
            ..Default::default()
        };
        let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), features);
        let outcome = gw
            .execute_batch(BatchOptions::default(), |batch| {
                let ra = batch.read("src/a.rs", ReadOptions::default())?;
                let rb = batch.read("src/b.rs", ReadOptions::default())?;
                batch.edit(
                    "src/a.rs",
                    vec![EditHunk {
                        start: 2,
                        end: 2,
                        old_anchor: "    1".to_owned(),
                        new_text: "    100".to_owned(),
                    }],
                    &ra.rev_short,
                )?;
                // src/b.rs 引入未闭合 '{' / Introduce unclosed '{' in src/b.rs.
                batch.edit(
                    "src/b.rs",
                    vec![EditHunk {
                        start: 1,
                        end: 3,
                        old_anchor: "pub fn b() -> i32 {\n    2\n}".to_owned(),
                        new_text: "pub fn b() -> i32 {\n    200".to_owned(),
                    }],
                    &rb.rev_short,
                )?;
                batch.write("src/created_tmp.rs", "pub fn tmp() {}\n", WriteOptions::default())?;
                Ok(())
            })
            .expect("SPEC 1.8/4.4: preflight failure keeps writes landed and returns NO_SQUASH report");

        assert_eq!(
            outcome.report.rejection_code,
            Some(RejectionCode::PreflightFailedNoSquash)
        );
        assert!(!outcome.report.squash_allowed);
        let pf = outcome.report.preflight.expect("preflight outcome");
        assert_eq!(pf.status, PreflightStatus::Failed);
        assert!(!pf.allow_squash);
        assert!(!outcome.report.diagnostics.is_empty());
        assert_eq!(
            outcome.report.diagnostics[0].path.as_deref(),
            Some("src/b.rs")
        );

        // 磁盘必须保留写后新内容，绝不回滚 / Disk must retain post-write content.
        assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 {\n    100\n}\n");
        assert_eq!(fx.read_disk("src/b.rs"), b"pub fn b() -> i32 {\n    200\n");
        assert_eq!(fx.read_disk("src/created_tmp.rs"), b"pub fn tmp() {}\n");
    }

    // 场景 B：注入假 Tier 2 编译报错 -> 保留写入 + squash_allowed=false + 附带 Tier 2 报错行，
    // 同时 journal 写前快照完整保留，随后可通过显式 rollback_committed_batch 精确撤销恢复。
    // Case B: Injectable fake Tier 2 compiler failure -> keeps writes + squash_allowed=false + diagnostics,
    // while pre-write snapshots remain in journal for future explicit rollback_committed_batch.
    {
        fx.seed_file("src/a.rs", orig_a);
        fx.seed_file("src/b.rs", orig_b);
        let _ = fs::remove_file(fx.workspace_root.join("src/created_tmp.rs"));

        let checker = Arc::new(FakePreflightChecker::new(
            TierCheckResult::Passed,
            TierCheckResult::Failed {
                diagnostics: vec![PreflightDiagnostic {
                    tier: 2,
                    path: Some("src/b.rs".to_owned()),
                    line: Some(2),
                    message: "mismatched types: expected i32, found &str".to_owned(),
                }],
            },
        ));
        let features = HarnessFeatures {
            enable_silent_preflight: true,
            ..Default::default()
        };
        let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
        let outcome = gw
            .execute_batch(BatchOptions::with_two_tier(), |batch| {
                let ra1 = batch.read("src/a.rs", ReadOptions::default())?;
                let e1 = batch.edit(
                    "src/a.rs",
                    vec![EditHunk {
                        start: 2,
                        end: 2,
                        old_anchor: "    1".to_owned(),
                        new_text: "    10".to_owned(),
                    }],
                    &ra1.rev_short,
                )?;
                // 同一批次内再次修改 src/a.rs / Second edit to src/a.rs within same batch.
                batch.edit(
                    "src/a.rs",
                    vec![EditHunk {
                        start: 2,
                        end: 2,
                        old_anchor: "    10".to_owned(),
                        new_text: "    20".to_owned(),
                    }],
                    &e1.after_rev_short,
                )?;
                let rb = batch.read("src/b.rs", ReadOptions::default())?;
                batch.edit(
                    "src/b.rs",
                    vec![EditHunk {
                        start: 2,
                        end: 2,
                        old_anchor: "    2".to_owned(),
                        new_text: "    \"bad\"".to_owned(),
                    }],
                    &rb.rev_short,
                )?;
                batch.write("src/new_file.rs", "pub fn x() {}\n", WriteOptions::default())?;
                Ok(())
            })
            .expect("tier 2 failure keeps writes and marks NO_SQUASH");

        assert_eq!(
            outcome.report.rejection_code,
            Some(RejectionCode::PreflightFailedNoSquash)
        );
        assert!(!outcome.report.squash_allowed);
        assert_eq!(outcome.report.diagnostics.len(), 1);
        assert_eq!(outcome.report.diagnostics[0].tier, 2);
        assert_eq!(outcome.report.diagnostics[0].line, Some(2));
        assert!(outcome.report.diagnostics[0]
            .message
            .contains("mismatched types"));

        // 写后内容保留在磁盘 / Writes remain landed on disk.
        assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 {\n    20\n}\n");
        assert_eq!(fx.read_disk("src/b.rs"), b"pub fn b() -> i32 {\n    \"bad\"\n}\n");
        assert_eq!(fx.read_disk("src/new_file.rs"), b"pub fn x() {}\n");

        // 验证 journal 快照仍保留，且显式调用 rollback_committed_batch 可按字节精确恢复！
        // Verify journal snapshots remain intact and explicit rollback_committed_batch restores exact bytes.
        let rb_report = gw
            .rollback_committed_batch(outcome.report.batch_id)
            .expect("explicit rollback_committed_batch succeeds");
        assert!(rb_report.all_restored);
        assert!(rb_report.conflicts.is_empty());
        assert_eq!(fx.read_disk("src/a.rs"), orig_a);
        assert_eq!(fx.read_disk("src/b.rs"), orig_b);
        assert_eq!(
            compute_blake3(&fx.read_disk("src/a.rs")).0,
            compute_blake3(orig_a).0
        );
        assert!(!fx.workspace_root.join("src/new_file.rs").exists());
    }
}

#[test]
fn batch_preflight_timeout_marked_skipped_without_failing_or_rolling_back() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.rs", b"pub fn a() -> i32 { 1 }\n");
    fx.seed_file("src/b.rs", b"pub fn b() -> i32 { 2 }\n");

    let checker = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Passed,
        TierCheckResult::TimedOut,
    ));
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        features,
        checker.clone(),
    );

    let outcome = gw
        .execute_batch(BatchOptions::with_two_tier(), |batch| {
            let ra = batch.read("src/a.rs", ReadOptions::default())?;
            let rb = batch.read("src/b.rs", ReadOptions::default())?;
            batch.edit(
                "src/a.rs",
                vec![EditHunk {
                    start: 1,
                    end: 1,
                    old_anchor: "1".to_owned(),
                    new_text: "99".to_owned(),
                }],
                &ra.rev_short,
            )?;
            batch.edit(
                "src/b.rs",
                vec![EditHunk {
                    start: 1,
                    end: 1,
                    old_anchor: "{ 2 }".to_owned(),
                    new_text: "{ 88 }".to_owned(),
                }],
                &rb.rev_short,
            )?;
            Ok(())
        })
        .expect("timeout must be marked skipped and NOT fail or roll back");

    let pf = outcome.report.preflight.expect("preflight outcome");
    assert_eq!(pf.tier1_status, PreflightStatus::Passed);
    assert_eq!(pf.tier2_status, PreflightStatus::Skipped);
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert!(pf.allow_squash);
    assert!(outcome.report.squash_allowed);
    assert_eq!(outcome.report.rejection_code, None);

    // 写入保留落地且放行折叠，绝不误杀回滚 / Writes remain applied on disk and squash is allowed.
    assert_eq!(fx.read_disk("src/a.rs"), b"pub fn a() -> i32 { 99 }\n");
    assert_eq!(fx.read_disk("src/b.rs"), b"pub fn b() -> i32 { 88 }\n");
}

#[test]
fn explicit_rollback_api_restores_exact_bytes_and_preserves_external_modification() {
    let fx = TestFixture::new();
    let orig_clean = b"pub fn clean() -> i32 { 1 }\n";
    let orig_ext = b"pub fn ext() -> i32 { 2 }\n";
    fx.seed_file("src/clean.rs", orig_clean);
    fx.seed_file("src/ext.rs", orig_ext);

    let checker = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Passed,
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 2,
                path: Some("src/clean.rs".to_owned()),
                line: Some(1),
                message: "simulated compile error".to_owned(),
            }],
        },
    ));
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);

    gw.begin_batch(BatchOptions::with_two_tier())
        .expect("begin batch");
    let rc = gw.read("src/clean.rs", ReadOptions::default()).unwrap();
    let re = gw.read("src/ext.rs", ReadOptions::default()).unwrap();

    gw.edit(
        "src/clean.rs",
        vec![EditHunk {
            start: 1,
            end: 1,
            old_anchor: "1".to_owned(),
            new_text: "100".to_owned(),
        }],
        &rc.rev_short,
    )
    .expect("edit clean");
    gw.edit(
        "src/ext.rs",
        vec![EditHunk {
            start: 1,
            end: 1,
            old_anchor: "{ 2 }".to_owned(),
            new_text: "{ 200 }".to_owned(),
        }],
        &re.rev_short,
    )
    .expect("edit ext");

    // 先 commit_batch：预检失败但保留写入（不回滚），同时保留快照以供显式撤销。
    // First commit_batch: preflight fails yet writes stay landed, with snapshots kept for explicit undo.
    let report = gw.commit_batch().expect("commit_batch keeps writes");
    assert_eq!(
        report.rejection_code,
        Some(RejectionCode::PreflightFailedNoSquash)
    );
    assert!(!report.squash_allowed);
    assert_eq!(fx.read_disk("src/clean.rs"), b"pub fn clean() -> i32 { 100 }\n");
    assert_eq!(fx.read_disk("src/ext.rs"), b"pub fn ext() -> i32 { 200 }\n");

    // 外部用户在显式回滚前修改了 src/ext.rs / External user edits src/ext.rs before explicit rollback.
    let user_external_bytes = b"pub fn ext() -> i32 { 999 } // user edit\n";
    fx.seed_file("src/ext.rs", user_external_bytes);

    // 显式调用回滚 API（Rewind / 撤销）：src/ext.rs 触发 RESTORE_EXTERNAL_MODIFIED 保护不被覆盖，
    // 无冲突文件 src/clean.rs 按 BLAKE3 快照精确恢复！
    // Explicit rollback API: src/ext.rs hits RESTORE_EXTERNAL_MODIFIED and stays untouched,
    // while clean src/clean.rs is restored byte-for-byte from its BLAKE3 snapshot.
    let rb = gw
        .rollback_committed_batch(report.batch_id)
        .expect("explicit rollback returns report");
    assert!(!rb.all_restored);
    assert_eq!(rb.restored_paths, vec!["src/clean.rs".to_owned()]);
    assert_eq!(rb.conflicts.len(), 1);
    assert_eq!(rb.conflicts[0].code, RejectionCode::RestoreExternalModified);
    assert_eq!(rb.conflicts[0].path_display, "src/ext.rs");

    assert_eq!(fx.read_disk("src/ext.rs"), user_external_bytes);
    assert_eq!(fx.read_disk("src/clean.rs"), orig_clean);

    let _ = RevertMode::FilesOnly;
}

#[test]
fn path_escape_and_workspace_locked_are_rejected() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"pub fn ok() {}\n");

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

    let esc = gw
        .read("../outside.txt", ReadOptions::default())
        .expect_err("path traversal must fail");
    assert!(matches!(esc, ToolsError::PathEscape { .. }));

    // 模拟另一并发写租约占用工作区 -> WORKSPACE_LOCKED。
    // Simulate another active write lease holding workspace lock -> WORKSPACE_LOCKED.
    let lock_handle = gw.write_lock();
    let _held = lock_handle.lock().expect("acquire external lock");
    let locked_err = gw
        .write("src/other.rs", "x", WriteOptions::default())
        .expect_err("concurrent write under active lease must fail");
    assert_eq!(
        locked_err.rejection_code(),
        Some(RejectionCode::WorkspaceLocked)
    );
}

#[test]
fn preflight_tier1_skip_on_uncertainty_never_false_positives_and_supports_injectable_tool_runner() {
    struct MockToolRunner {
        fail_ext: &'static str,
    }
    impl SyntaxToolRunner for MockToolRunner {
        fn check_syntax(
            &self,
            _workspace_root: &Path,
            ext_lower: &str,
            _file_path: &Path,
        ) -> SyntaxToolOutcome {
            if ext_lower == self.fail_ext {
                SyntaxToolOutcome::Failed {
                    line: Some(3),
                    message: "mock native syntax error".to_owned(),
                }
            } else if matches!(ext_lower, "rs" | "js" | "ts") {
                SyntaxToolOutcome::Passed
            } else {
                SyntaxToolOutcome::Unavailable
            }
        }
    }

    let fx = TestFixture::new();

    // 三个历史误报回归夹具（无论原生工具还是保守词法兜底，一律不得判 Failed）：
    // Three required non-false-positive regression fixtures (never Failed under either native tool or fallback):
    // 1) pub fn get<'a>(&'a self) -> &'a str { "ok" }
    // 2) const s = 'hello (world';
    // 3) let s = r#"("#; (and fn wrapper for full Rust AST tool)
    fx.seed_file(
        "src/life_fixture.rs",
        br#"pub struct Holder<'x>(&'x str);
impl<'x> Holder<'x> {
    pub fn get<'a>(&'a self) -> &'a str { "ok" }
}
"#,
    );
    fx.seed_file("src/js_single.js", b"const s = 'hello (world';
");
    fx.seed_file("src/raw_stmt.rs", br##"let s = r#"("#;"##);
    fx.seed_file("src/raw_fn.rs", br##"pub fn raw_fn() { let _s = r#"("#; }"##);
    fx.seed_file("src/tpl.js", b"const tpl = `unclosed ( in template 1`;
");
    fx.seed_file("src/script.py", b"def bad_or_unknown(: pass
");
    fx.seed_file("src/app.ts", b"export const s: string = 'hello (world';
");
    fx.seed_file(
        "src/bad_line.rs",
        b"fn f() { let _s = \"abc\\\n\"; let _broken = [; }\n",
    );

    let tf = |rel: &str| TouchedFile {
        path_display: rel.to_owned(),
        abs_path: fx.workspace_root.join(rel),
        operation: ChangeOperation::Replace,
    };

    // 1. 保守词法兜底（强制无外部工具）：生命周期、原始字符串、模板字符串、未知语言(.py/.ts)一律 Skipped 且允许折叠；
    //    明确错误（如 fn 内真实未闭合 [ ）精确报错并定位行号。
    let fallback_checker =
        SyntaxPreflightChecker::with_runner(Arc::new(UnavailableSyntaxToolRunner));

    for rel in [
        "src/life_fixture.rs",
        "src/raw_stmt.rs",
        "src/raw_fn.rs",
        "src/tpl.js",
        "src/script.py",
        "src/app.ts",
    ] {
        let out = run_preflight_gate(&fallback_checker, &fx.workspace_root, &[tf(rel)], false, Duration::from_secs(1));
        assert_ne!(
            out.tier1_status, PreflightStatus::Failed,
            "{rel} must never fail Tier 1 conservatively: {:?}",
            out.diagnostics
        );
        assert_eq!(
            out.tier1_status, PreflightStatus::Skipped,
            "{rel} should be skipped cleanly under fallback"
        );
        assert!(out.allow_squash);
    }

    let js_single_fallback = run_preflight_gate(
        &fallback_checker,
        &fx.workspace_root,
        &[tf("src/js_single.js")],
        false,
        Duration::from_secs(1),
    );
    assert_ne!(js_single_fallback.tier1_status, PreflightStatus::Failed);
    assert!(js_single_fallback.allow_squash);

    let fallback_bad = run_preflight_gate(
        &fallback_checker,
        &fx.workspace_root,
        &[tf("src/bad_line.rs")],
        false,
        Duration::from_secs(1),
    );
    assert_eq!(fallback_bad.tier1_status, PreflightStatus::Failed);
    assert_eq!(fallback_bad.diagnostics[0].line, Some(2));

    // 2. 默认预检器（优先调用 node/rustfmt，若机器无对应工具则自动降级且同样绝不误报 Failed）：
    let default_checker = DefaultPreflightChecker;
    for rel in ["src/life_fixture.rs", "src/js_single.js", "src/raw_fn.rs"] {
        let out = run_preflight_gate(&default_checker, &fx.workspace_root, &[tf(rel)], false, Duration::from_secs(1));
        assert_ne!(
            out.tier1_status, PreflightStatus::Failed,
            "default checker must not false-positive on {rel}: {:?}",
            out.diagnostics
        );
        assert!(out.allow_squash);
    }
    let no_tool_lang = run_preflight_gate(
        &fallback_checker,
        &fx.workspace_root,
        &[tf("src/script.py")],
        false,
        Duration::from_secs(1),
    );
    assert_eq!(no_tool_lang.tier1_status, PreflightStatus::Skipped);
    assert!(no_tool_lang.allow_squash);

    // 3. 可注入 SyntaxToolRunner trait 验证：mock 工具通过与报错无需真实外部命令。
    let mocked_ok = SyntaxPreflightChecker::with_runner(Arc::new(MockToolRunner { fail_ext: "never" }));
    let mock_ok_out = run_preflight_gate(
        &mocked_ok,
        &fx.workspace_root,
        &[tf("src/app.ts")],
        false,
        Duration::from_secs(1),
    );
    assert_eq!(mock_ok_out.tier1_status, PreflightStatus::Passed);

    let mocked_fail = SyntaxPreflightChecker::with_runner(Arc::new(MockToolRunner { fail_ext: "js" }));
    let mock_fail_out = run_preflight_gate(
        &mocked_fail,
        &fx.workspace_root,
        &[tf("src/js_single.js")],
        false,
        Duration::from_secs(1),
    );
    assert_eq!(mock_fail_out.tier1_status, PreflightStatus::Failed);
    assert!(!mock_fail_out.allow_squash);
    assert_eq!(mock_fail_out.diagnostics[0].line, Some(3));
}

#[test]
fn grep_regex_avoids_exponential_backtracking_and_supports_class_escapes_and_bounds() {
    let fx = TestFixture::new();
    let redos_text = format!("{}c\nuser_1234 item=99 \t value\n", "a".repeat(32));
    fx.seed_file("src/redos.txt", redos_text.as_bytes());

    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    for pat in ["(a+)+b", "((a+)+)+b", "(a|a)+b"] {
        let start = std::time::Instant::now();
        let res = gw
            .grep(pat, GrepOptions::default())
            .expect("Thompson NFA regex must run without OOM/error");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "pattern {pat} took too long: {elapsed:?}"
        );
        assert_eq!(res.matches.len(), 0);
    }

    let bounds = gw
        .grep(r"[\d]{2,4}", GrepOptions::default())
        .expect("character class escapes and bounded repeat");
    assert_eq!(bounds.matches.len(), 1);
    assert_eq!(bounds.matches[0].line, 2);

    let lazy = gw
        .grep(r"item=[\d]+?[\s]+value", GrepOptions::default())
        .expect("character class whitespace and lazy quantifier");
    assert_eq!(lazy.matches.len(), 1);
    assert_eq!(lazy.matches[0].line, 2);
}

#[test]
fn repeated_tool_sessions_and_preflights_reuse_one_internal_device() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    for i in 0..3 {
        let root = fx.workspace_root.join(format!("workspace-{i}"));
        fs::create_dir(&root).unwrap();
        let mut gw = ToolGateway::with_checker(
            root,
            store.clone(),
            HarnessFeatures {
                enable_silent_preflight: true,
                ..Default::default()
            },
            Arc::new(FakePreflightChecker::new(
                TierCheckResult::Passed,
                TierCheckResult::Passed,
            )),
        );
        let (workspace_id, session_id) = gw.bootstrap_session().unwrap();
        // Exercise the same no-input fallback as a runtime-attached gateway.
        gw.attach_session(workspace_id, session_id.clone());
        for j in 0..2 {
            gw.execute_batch(BatchOptions::with_two_tier(), |g| {
                g.write(&format!("change-{j}.rs"), "fn main() {}\n", WriteOptions::default())
            })
            .unwrap();
        }
        let counts: (i64, i64) = store.read_with(|c| {
            Ok((
                c.query_row("SELECT COUNT(*) FROM device", [], |r| r.get(0))?,
                c.query_row(
                    "SELECT COUNT(*) FROM event WHERE stream_id = ?1 AND type = 'file.preflight'",
                    [session_id.as_str()],
                    |r| r.get(0),
                )?,
            ))
        }).unwrap();
        assert_eq!(counts, (1, 2));
    }
}

#[test]
fn two_phase_journal_persists_prepared_uncertain_preflight_event_and_rolls_back_on_store_failure() {
    // Part A + C: prepared phase persisted before disk write; post-write store failure triggers rollback.
    let fx = TestFixture::new();
    fx.seed_file("src/small.rs", b"orig");

    let mut cfg = StoreConfig::new(&fx.store_root);
    cfg.simulated_free_bytes = Some(0);
    let store = Store::open(cfg).expect("open store with simulated full disk");

    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    let (_ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    let big_content = "x".repeat(40_000);
    let err = gw
        .execute_batch(BatchOptions::default(), |g| {
            g.write(
                "src/small.rs",
                &big_content,
                WriteOptions {
                    expected_rev: None,
                    force: true,
                },
            )
        })
        .expect_err("post-write put_blob > 32KiB must fail with StorageFull");
    assert!(
        matches!(err, ToolsError::Store(_)),
        "expected store error, got {err:?}"
    );
    // 磁盘不足要直说，不能让模型照“请重试”空转 / A full disk must be named, never reported as a transient failure.
    let text = err.to_string();
    assert!(text.contains("空间不足") && text.contains("1024 MB") && !text.contains("暂时出错"), "{text}");
    // 写盘后持久化失败，execute_batch 错误路径借助落盘前入列的 batch.entry_indices 回滚工作区磁盘字节。
    assert_eq!(fx.read_disk("src/small.rs"), b"orig");

    let events = gw
        .journal()
        .store()
        .list_events(sess_id.as_str(), 0, 100)
        .expect("list events");
    assert!(
        events
            .iter()
            .any(|e| e.event_id.as_str().starts_with("ev-fc-prep-")),
        "expected persisted file.change event from prepared phase"
    );

    // Part B: 第二阶段写盘 I/O 失败（父路径为普通文件导致 create_dir_all/落盘失败）必须标 uncertain 并返回 OPERATION_UNCERTAIN。
    let fx2 = TestFixture::new();
    fx2.seed_file("src/blocking_file", b"regular file blocking child");
    let mut gw2 = ToolGateway::new(
        &fx2.workspace_root,
        fx2.open_store(),
        HarnessFeatures::default(),
    );
    let (_ws2, sess2) = gw2.bootstrap_session().expect("bootstrap session 2");

    let unc_err = gw2
        .write(
            "src/blocking_file/child.rs",
            "cannot write beneath a regular file",
            WriteOptions::default(),
        )
        .expect_err("phase-2 disk write failure must return OPERATION_UNCERTAIN");
    assert_eq!(
        unc_err.rejection_code(),
        Some(RejectionCode::OperationUncertain)
    );
    assert!(
        gw2.journal()
            .entries()
            .iter()
            .any(|e| e.phase == ChangePhase::Uncertain && e.path_display == "src/blocking_file/child.rs"),
        "journal must mark failed disk write as Uncertain"
    );
    let events2 = gw2
        .journal()
        .store()
        .list_events(sess2.as_str(), 0, 100)
        .expect("list events 2");
    assert!(events2
        .iter()
        .any(|e| e.event_id.as_str().starts_with("ev-fc-uncertain-")));

    // Part D: 批次提交后 store event 流中包含 file.preflight 持久化记录。
    fx2.seed_file("src/ok.rs", b"pub fn a() {}\n");
    gw2.begin_batch(BatchOptions::default())
        .expect("begin batch");
    gw2.write(
        "src/ok.rs",
        "pub fn b() {}\n",
        WriteOptions {
            force: true,
            ..WriteOptions::default()
        },
    )
    .expect("write ok");
    let _rep = gw2.commit_batch().expect("commit batch");
    let events_after = gw2
        .journal()
        .store()
        .list_events(sess2.as_str(), 0, 100)
        .expect("list events after commit");
    let pf_ev = events_after
        .iter()
        .find(|e| e.event_type == "file.preflight")
        .expect("expected persisted file.preflight event");
    assert_eq!(pf_ev.payload_json["status"], "passed");
}

fn create_dir_link_or_junction(link: &Path, target: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).map_err(|e| e.to_string())
    }
    #[cfg(windows)]
    {
        match std::os::windows::fs::symlink_dir(target, link) {
            Ok(()) => Ok(()),
            Err(_) => {
                let status = harness_process::command("cmd")
                    .args([
                        "/C",
                        "mklink",
                        "/J",
                        &link.to_string_lossy(),
                        &target.to_string_lossy(),
                    ])
                    .output()
                    .map_err(|e| e.to_string())?;
                if status.status.success() {
                    Ok(())
                } else {
                    Err(String::from_utf8_lossy(&status.stderr).into_owned())
                }
            }
        }
    }
}

#[test]
fn symlink_and_junction_are_skipped_by_grep_and_checked_against_workspace_root() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_secret");
    fs::create_dir_all(&outside_dir).expect("create outside dir");
    fs::write(outside_dir.join("secret.txt"), b"token = TOP_SECRET\n").expect("write secret");

    fx.seed_file("inside_target/real.rs", b"pub fn marker_inside() {}\n");

    let gone_dir = fx._tmp.path().join("outside_gone");
    fs::create_dir_all(&gone_dir).expect("create gone dir");

    let link_out = fx.workspace_root.join("link_out");
    let link_in = fx.workspace_root.join("link_in");
    let link_dangling = fx.workspace_root.join("link_dangling");

    create_dir_link_or_junction(&link_out, &outside_dir).expect("create outside link/junction");
    create_dir_link_or_junction(&link_in, &fx.workspace_root.join("inside_target"))
        .expect("create inside link/junction");
    create_dir_link_or_junction(&link_dangling, &gone_dir).expect("create dangling link/junction");
    fs::remove_dir(&gone_dir).expect("remove gone_dir to make link dangling");

    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    // 1. grep 不得跟随软链/junction 泄露外部内容，也不得重复遍历区内软链。
    let grep_res = gw
        .grep("TOP_SECRET|marker_inside", GrepOptions::default())
        .expect("grep with links");
    assert_eq!(grep_res.matches.len(), 1);
    assert_eq!(grep_res.matches[0].path, "inside_target/real.rs");

    // 2. 读取逃出工作区的链接与悬挂外部链接必须被 PathEscape 拒绝。
    let err_out = gw
        .read("link_out/secret.txt", ReadOptions::default())
        .expect_err("outside link read must escape");
    assert!(matches!(err_out, ToolsError::PathEscape { .. }));

    let err_dangling = gw
        .read("link_dangling/anything.txt", ReadOptions::default())
        .expect_err("dangling outside link must escape");
    assert!(matches!(err_dangling, ToolsError::PathEscape { .. }));

    // 3. 工作区内合法链接路径在读写时归一化到真实目标路径。
    let read_in = gw
        .read("link_in/real.rs", ReadOptions::default())
        .expect("read through inside link succeeds");
    assert_eq!(read_in.path, "inside_target/real.rs");
}

#[test]
fn windows_verbatim_prefix_and_case_consistent_path_resolution() {
    let fx = TestFixture::new();
    fx.seed_file("src/SubDir/ModFile.rs", b"pub fn v() -> i32 { 7 }\n");

    #[cfg(windows)]
    let gw_root = {
        let canon = fs::canonicalize(&fx.workspace_root).expect("canon");
        let s = canon.to_string_lossy();
        if s.starts_with(r"\\?\") {
            canon
        } else {
            PathBuf::from(format!(r"\\?\{s}"))
        }
    };
    #[cfg(not(windows))]
    let gw_root = fx.workspace_root.clone();

    let gw = ToolGateway::new(&gw_root, fx.open_store(), HarnessFeatures::default());
    let read_res = gw
        .read("src/SubDir/ModFile.rs", ReadOptions::default())
        .expect("verbatim root prefix must not cause PathEscape");
    assert_eq!(read_res.path, "src/SubDir/ModFile.rs");
}

#[test]
fn readonly_batch_without_squash_reports_readonly_tx_no_auto_squash() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"pub fn keep() {}\n");

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let _b1 = gw
        .begin_batch(BatchOptions::default())
        .expect("begin readonly batch");
    let _r = gw
        .read("src/lib.rs", ReadOptions::default())
        .expect("read during batch");
    let rep1 = gw.commit_batch().expect("commit readonly batch");
    assert!(!rep1.squash_allowed);
    assert_eq!(
        rep1.rejection_code,
        Some(RejectionCode::ReadonlyTxNoAutoSquash)
    );

    let _b2 = gw
        .begin_batch(BatchOptions {
            squash_transaction: true,
            ..BatchOptions::default()
        })
        .expect("begin explicit squash batch");
    let rep2 = gw.commit_batch().expect("commit squash batch");
    assert!(rep2.squash_allowed);
    assert_eq!(rep2.rejection_code, None);
}

#[test]
fn glob_star_respects_directory_boundaries_and_expands_multiple_braces() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.rs", b"pub fn ghit() {}\n");
    fx.seed_file("src/b.ts", b"export function ghit() {}\n");
    fx.seed_file("src/nested/deep/a.rs", b"pub fn ghit() {}\n");
    fx.seed_file("tests/helper.rs", b"pub fn ghit() {}\n");
    fx.seed_file("test_top.rs", b"pub fn ghit() {}\n");

    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    let single_star = gw
        .grep(
            "ghit",
            GrepOptions {
                glob: Some("src/*.rs".to_owned()),
                ..GrepOptions::default()
            },
        )
        .expect("src/*.rs grep");
    let paths: Vec<_> = single_star.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["src/a.rs"]);

    let q_mark = gw
        .grep(
            "ghit",
            GrepOptions {
                glob: Some("src?a.rs".to_owned()),
                ..GrepOptions::default()
            },
        )
        .expect("src?a.rs grep");
    assert!(q_mark.matches.is_empty(), "? must never match /");

    let no_slash = gw
        .grep(
            "ghit",
            GrepOptions {
                glob: Some("test*.rs".to_owned()),
                ..GrepOptions::default()
            },
        )
        .expect("test*.rs grep");
    let no_slash_paths: Vec<_> = no_slash.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(no_slash_paths, vec!["test_top.rs"]);

    let multi_brace = gw
        .grep(
            "ghit",
            GrepOptions {
                glob: Some("src/{a,b}.{rs,ts}".to_owned()),
                ..GrepOptions::default()
            },
        )
        .expect("multi brace grep");
    let mut brace_paths: Vec<_> = multi_brace
        .matches
        .iter()
        .map(|m| m.path.as_str())
        .collect();
    brace_paths.sort();
    assert_eq!(brace_paths, vec!["src/a.rs", "src/b.ts"]);
}

#[test]
fn glob_patterns_may_start_with_dot_slash_or_the_workspace_path() {
    let fx = TestFixture::new();
    for rel in ["top.rs", "src/a.rs", "src/nested/b.rs", "tests/c.rs"] {
        fx.seed_file(rel, b"pub fn ghit() {}\n");
    }
    let gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::default(),
    );
    let glob = |pat: &str| gw.glob(pat, GlobOptions::default()).map(|r| r.files);
    let root = fx.workspace_root.display().to_string();

    assert_eq!(
        glob("./src/**/*.rs").unwrap(),
        ["src/a.rs", "src/nested/b.rs"]
    );
    assert_eq!(glob(r".\src\*.rs").unwrap(), ["src/a.rs"]);
    assert_eq!(glob(&format!("{root}/src/*.rs")).unwrap(), ["src/a.rs"]);
    assert_eq!(
        glob(&format!("{{{root}/src,./tests}}/*.rs")).unwrap(),
        ["src/a.rs", "tests/c.rs"]
    );
    #[cfg(windows)]
    assert_eq!(
        glob(&format!(r"{}\src\*.rs", root.to_ascii_uppercase())).unwrap(),
        ["src/a.rs"]
    );

    // A bare name still matches in every directory; written from the root it means the root only.
    assert_eq!(glob("*.rs").unwrap().len(), 4);
    assert_eq!(glob("./*.rs").unwrap(), ["top.rs"]);
    assert_eq!(glob(&format!("{root}/*.rs")).unwrap(), ["top.rs"]);

    let hits = gw
        .grep(
            "ghit",
            GrepOptions {
                glob: Some("./src/*.rs".to_owned()),
                ..GrepOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        hits.matches
            .iter()
            .map(|m| m.path.as_str())
            .collect::<Vec<_>>(),
        ["src/a.rs"]
    );

    // Patterns that can never match say so instead of reporting no files.
    let outside = fx
        .workspace_root
        .with_file_name("elsewhere")
        .display()
        .to_string();
    for pat in [
        format!("{outside}/*.rs"),
        "../elsewhere/*.rs".to_owned(),
        "/src/*.rs".to_owned(),
    ] {
        let got = glob(&pat);
        assert!(
            matches!(got, Err(ToolsError::PathEscape { .. })),
            "{pat}: {got:?}"
        );
    }
}

#[test]
fn rollback_aggregates_multi_edits_per_file_and_survives_external_dir_replacement() {
    let fx = TestFixture::new();
    let v0 = b"pub fn ver() -> i32 { 0 }\n";
    let d0 = b"pub fn doomed() -> i32 { 0 }\n";
    fx.seed_file("src/multi.rs", v0);
    fx.seed_file("src/doomed.rs", d0);

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let b = gw
        .begin_batch(BatchOptions::default())
        .expect("begin batch");

    gw.write(
        "src/multi.rs",
        "pub fn ver() -> i32 { 1 }\n",
        WriteOptions {
            force: true,
            ..WriteOptions::default()
        },
    )
    .expect("edit 1");
    gw.write(
        "src/multi.rs",
        "pub fn ver() -> i32 { 2 }\n",
        WriteOptions {
            force: true,
            ..WriteOptions::default()
        },
    )
    .expect("edit 2");
    gw.write(
        "src/doomed.rs",
        "pub fn doomed() -> i32 { 1 }\n",
        WriteOptions {
            force: true,
            ..WriteOptions::default()
        },
    )
    .expect("edit doomed");

    let rep = gw.commit_batch().expect("commit batch");
    assert_eq!(rep.batch_id, b);

    // 外部删除 src/doomed.rs 并改放一个同名目录 / External user replaces src/doomed.rs with a directory.
    let doomed_abs = fx.workspace_root.join("src/doomed.rs");
    fs::remove_file(&doomed_abs).expect("remove doomed file");
    fs::create_dir_all(&doomed_abs).expect("replace doomed file with dir");

    let rb = gw
        .rollback_committed_batch(b)
        .expect("rollback continues past dir replacement conflict");
    assert!(!rb.all_restored);
    assert_eq!(rb.restored_paths, vec!["src/multi.rs".to_owned()]);
    assert_eq!(rb.conflicts.len(), 1);
    assert_eq!(rb.conflicts[0].code, RejectionCode::RestoreExternalModified);
    assert_eq!(rb.conflicts[0].path_display, "src/doomed.rs");
    assert_eq!(fx.read_disk("src/multi.rs"), v0);
    assert!(doomed_abs.is_dir());
}

#[test]
fn shortened_file_rejection_slices_stay_clamped_and_valid() {
    let fx = TestFixture::new();
    fx.seed_file(
        "src/shrink.rs",
        b"l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n",
    );

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let r = gw
        .read("src/shrink.rs", ReadOptions::default())
        .expect("read original 10 lines");

    // 外部将文件缩短为 2 行 / Shorten file on disk to 2 lines.
    fx.seed_file("src/shrink.rs", b"only1\nonly2\n");

    let stale_err = gw
        .edit(
            "src/shrink.rs",
            vec![EditHunk {
                start: 8,
                end: 10,
                old_anchor: "l8".to_owned(),
                new_text: "x".to_owned(),
            }],
            &r.rev_short,
        )
        .expect_err("stale revision must fail");
    assert_eq!(stale_err.rejection_code(), Some(RejectionCode::StaleRevision));
    let stale_detail = stale_err.rejection_detail().expect("stale detail");
    let st_start = stale_detail["slice"]["start_line"].as_u64().unwrap();
    let st_end = stale_detail["slice"]["end_line"].as_u64().unwrap();
    assert!(
        st_start <= st_end
            && !stale_detail["slice"]["numbered_lines"]
                .as_str()
                .unwrap()
                .is_empty()
    );

    let fresh = gw
        .read("src/shrink.rs", ReadOptions::default())
        .expect("read shortened file");
    let anchor_err = gw
        .edit(
            "src/shrink.rs",
            vec![EditHunk {
                start: 8,
                end: 10,
                // 文件缩短后行号越界，且 "only" 全文出现两次 -> 不重定位。
                old_anchor: "only".to_owned(),
                new_text: "x".to_owned(),
            }],
            &fresh.rev_short,
        )
        .expect_err("out of range line on shortened file must fail");
    assert_eq!(anchor_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    let anc_detail = anchor_err.rejection_detail().expect("anchor detail");
    let ctx_slice = anc_detail["context_slice"].as_str().unwrap();
    assert!(ctx_slice.contains("1: only1") && ctx_slice.contains("2: only2"));
}

#[test]
fn atomic_write_bytes_cas_blocks_pre_rename_external_write() {
    let fx = TestFixture::new();
    fx.seed_file("src/cas.txt", b"v1");
    let (v1_hash, _) = compute_blake3(b"v1");
    let abs = fx.workspace_root.join("src/cas.txt");

    // 模拟在 prepare 与 rename 之间外部进程抢先修改文件 / Simulate concurrent external write before rename.
    fx.seed_file("src/cas.txt", b"v2");
    let cas_err = atomic_write_bytes_cas(&abs, Some(&v1_hash), b"v3")
        .expect_err("pre-rename CAS mismatch must reject");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/cas.txt"), b"v2");
}
#[test]
fn preflight_rustfmt_stdin_respects_cargo_edition_and_allows_missing_mod() {
    let fx = TestFixture::new();
    fx.seed_file(
        "Cargo.toml",
        b"[package]\nname = \"demo_r2\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    fx.seed_file(
        "src/lib.rs",
        b"pub mod missing_sub;\npub fn ok() { let _ = gen { yield 1; }; }\n",
    );

    let file_path = fx.workspace_root.join("src/lib.rs");
    assert_eq!(detect_rust_edition(&fx.workspace_root, &file_path), "2024");
    assert_eq!(
        detect_rust_edition(&fx.workspace_root, &fx.workspace_root.join("unrelated/foo.rs")),
        "2024"
    );

    // 确认组件缺失、无法解析子模块或未知非零退出一律判 Skipped；仅真实 syntax error + --> 判 Failed。
    assert_eq!(
        classify_rustfmt_output(
            false,
            "error: toolchain 'stable-x86_64' does not have the component 'rustfmt' for target 'x86_64'; 'rustfmt' is not installed"
        ),
        SyntaxToolOutcome::Skipped
    );
    assert_eq!(
        classify_rustfmt_output(
            false,
            "error: couldn't read src\\missing_sub.rs: The system cannot find the file specified. (os error 2)"
        ),
        SyntaxToolOutcome::Skipped
    );
    assert!(matches!(
        classify_rustfmt_output(
            false,
            "error: expected one of `;` or `as`, found keyword `fn`\n --> stdin:2:1\n"
        ),
        SyntaxToolOutcome::Failed { line: Some(2), .. }
    ));

    // 若宿主机装有支持 2024 的 rustfmt，验证真实 stdin 执行不因 missing_sub 或 2024 gen 报错。
    let runner = SystemSyntaxToolRunner::default();
    let outcome = runner.check_syntax(&fx.workspace_root, "rs", &file_path);
    assert!(
        matches!(
            outcome,
            SyntaxToolOutcome::Passed | SyntaxToolOutcome::Skipped | SyntaxToolOutcome::Unavailable
        ),
        "rustfmt stdin on missing_sub + edition 2024 must never false-positive fail: {outcome:?}"
    );
}

#[test]
fn preflight_tool_runner_timeout_and_dash_prefixed_filename_handling() {
    let fx = TestFixture::new();
    fx.seed_file("-v.js", b"const ok = 1;\n");
    fx.seed_file("-bad.js", b"const broken = (\n");

    // 1. 以 '-' 开头的文件名必须经过 ./ 保护，且真实调用 node --check -- ./-v.js 不得误触发帮助退出。
    assert_eq!(
        safe_cli_path_arg(Path::new("-v.js")),
        PathBuf::from("./-v.js")
    );
    assert_eq!(
        classify_node_output(false, "Error: Cannot find module './foo.js'\n"),
        SyntaxToolOutcome::Skipped
    );
    assert!(matches!(
        classify_node_output(false, "SyntaxError: Unexpected end of input\n"),
        SyntaxToolOutcome::Failed { .. }
    ));

    let runner = SystemSyntaxToolRunner::default();
    let ok_outcome = runner.check_syntax(&fx.workspace_root, "js", &fx.workspace_root.join("-v.js"));
    if ok_outcome != SyntaxToolOutcome::Unavailable {
        assert_eq!(
            ok_outcome,
            SyntaxToolOutcome::Passed,
            "'-v.js' valid JS must pass under node --check with '--' & './' protection"
        );
        let bad_outcome =
            runner.check_syntax(&fx.workspace_root, "js", &fx.workspace_root.join("-bad.js"));
        assert!(
            matches!(bad_outcome, SyntaxToolOutcome::Failed { .. }),
            "'-bad.js' invalid JS must fail under node --check: {bad_outcome:?}"
        );
    }

    // 2. 子进程超时必须 kill 并返回 TimedOut（对应 Tier 1 Skipped）。
    #[cfg(windows)]
    let slow_cmd = {
        let mut c = harness_process::command("ping");
        c.args(["-n", "6", "127.0.0.1"]);
        c
    };
    #[cfg(not(windows))]
    let slow_cmd = {
        let mut c = harness_process::command("sleep");
        c.arg("5");
        c
    };
    let timeout_res = run_command_with_timeout(slow_cmd, None, Duration::from_millis(80));
    assert!(
        matches!(timeout_res, CommandExecOutcome::TimedOut),
        "slow external checker must return TimedOut instead of hanging: {timeout_res:?}"
    );
}

#[test]
fn resolve_workspace_path_rejects_two_hop_dangling_symlink_escape_and_physical_dotdot() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_hop_root");
    let outside_sub = outside_dir.join("sub");
    fs::create_dir_all(&outside_sub).expect("create outside_hop_root/sub");

    // 构造两跳路径：workspace/hop1 -> outside_hop_root，workspace/hop2 -> hop1/sub，再删掉 outside_hop_root/sub 使两跳链成为悬挂软链。
    let hop1 = fx.workspace_root.join("hop1");
    let hop2 = fx.workspace_root.join("hop2");
    if let Err(reason) = create_dir_link_or_junction(&hop1, &outside_dir) {
        eprintln!("skip symlink test on host without link privilege (hop1): {reason}");
        return;
    }
    if let Err(reason) = create_dir_link_or_junction(&hop2, &hop1.join("sub")) {
        eprintln!("skip symlink test on host without link privilege (hop2): {reason}");
        return;
    }

    // 验证 .. 在遇到软链时不作纯词法消除：workspace/hop1/../outside_secret.txt 在物理上会先进入 outside_dir 再回退到 tmp 根目录。
    let err_dotdot = resolve_workspace_path(&fx.workspace_root, "hop1/../outside_secret.txt")
        .expect_err("physical '..' after symlink must not collapse lexically into workspace");
    assert!(matches!(err_dotdot, ToolsError::PathEscape { .. }));

    // 删掉 outside_sub 与 outside_dir，使 hop2 -> hop1/sub 成为两跳悬挂软链，然后请求 hop2/new_escape.txt。
    fs::remove_dir(&outside_sub).expect("remove outside_sub");
    fs::remove_dir(&outside_dir).expect("remove outside_dir");

    let err_dangling = resolve_workspace_path(&fx.workspace_root, "hop2/new_escape.txt")
        .expect_err("two-hop dangling symlink escaping workspace must be rejected with PathEscape");
    assert!(matches!(err_dangling, ToolsError::PathEscape { .. }));
}

#[test]
fn force_write_cas_and_stale_abort_cleanup_and_preflight_sqlite_sync() {
    let fx = TestFixture::new();
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };

    let checker_pass = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Passed,
        TierCheckResult::Passed,
    ));
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        features.clone(),
        checker_pass,
    );
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    // 1. STALE_REVISION 中止清理验证：在 prepare 与 write 之间模拟磁盘外部并发篡改，abort 后 SQLite 无任何 prepared 残留。
    fx.seed_file("src/abort_me.txt", b"initial");
    let wp = resolve_workspace_path(&fx.workspace_root, "src/abort_me.txt").expect("resolve");
    let mut direct_journal =
        ChangeJournal::with_session(fx.open_store(), ws_id.clone(), sess_id);
    let idx = direct_journal
        .prepare_change(
            None,
            &wp,
            ChangeOperation::Replace,
            Some(b"initial"),
        )
        .expect("prepare change in SQLite");
    assert_eq!(
        fx.open_store()
            .count_file_changes_in_phase(&ws_id, "prepared")
            .expect("count prepared"),
        1
    );

    let (initial_hash, _) = compute_blake3(b"initial");
    fx.seed_file("src/abort_me.txt", b"external_raced");
    let cas_err = atomic_write_bytes_cas(&wp.abs, Some(&initial_hash), b"stale_write")
        .expect_err("pre-rename CAS must reject concurrent write even for force callers");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    direct_journal.abort_prepared_change(idx);
    assert_eq!(
        fx.open_store()
            .count_file_changes_in_phase(&ws_id, "prepared")
            .expect("count prepared after abort"),
        0,
        "STALE_REVISION abort must leave zero prepared rows in SQLite"
    );

    // 2. 新建文件的 pre-rename CAS（before = None）在 rename 前被外部创建同类文件时也必须拒写。
    let absent_abs = fx.workspace_root.join("src/race_create.rs");
    fx.seed_file("src/race_create.rs", b"external_created_first");
    let force_race_err = atomic_write_bytes_cas(&absent_abs, None, b"agent_force_write")
        .expect_err("CAS with expected_before=None must reject externally created file");
    assert_eq!(
        force_race_err.rejection_code(),
        Some(RejectionCode::StaleRevision)
    );
    assert_eq!(fx.read_disk("src/race_create.rs"), b"external_created_first");

    // 3. ToolGateway force:true 新建 + commit_batch 通过后，SQLite file_change.preflight_status 同步更新为 passed，且 0 prepared 残留。
    gw.begin_batch(BatchOptions::default())
        .expect("begin batch 1");
    gw.write(
        "src/force_ok.rs",
        "pub fn ok_file() -> i32 { 1 }\n",
        WriteOptions {
            expected_rev: None,
            force: true,
        },
    )
    .expect("force write ok_file");
    let report_pass = gw.commit_batch().expect("commit passed batch");
    assert_eq!(
        report_pass.preflight.as_ref().expect("preflight outcome").status,
        PreflightStatus::Passed
    );

    let store_check = fx.open_store();
    assert_eq!(
        store_check
            .count_file_changes_in_phase(&ws_id, "prepared")
            .expect("zero prepared after pass commit"),
        0
    );
    let passed_cid = &gw.journal().entries().last().expect("applied entry").change_id;
    assert_eq!(
        store_check
            .get_file_change_status(passed_cid)
            .expect("query file_change status"),
        Some(("applied".to_owned(), "passed".to_owned()))
    );

    // 4. 真实 Tier 1 失败批次后，SQLite file_change.preflight_status 同步更新为 failed（不回滚磁盘、禁 squash）。
    let checker_fail = Arc::new(FakePreflightChecker::new(
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 1,
                path: Some("src/force_fail.rs".to_owned()),
                line: Some(1),
                message: "syntax error".to_owned(),
            }],
        },
        TierCheckResult::Passed,
    ));
    let fx2 = TestFixture::new();
    let mut gw_fail = ToolGateway::with_checker(
        &fx2.workspace_root,
        fx2.open_store(),
        features,
        checker_fail,
    );
    let (ws2, _sess2) = gw_fail.bootstrap_session().expect("bootstrap session 2");
    gw_fail
        .begin_batch(BatchOptions::default())
        .expect("begin batch 2");
    gw_fail
        .write(
            "src/force_fail.rs",
            "pub fn bad_file( {\n",
            WriteOptions {
                expected_rev: None,
                force: true,
            },
        )
        .expect("force write bad_file");
    let report_fail = gw_fail.commit_batch().expect("commit failed batch");
    assert_eq!(
        report_fail.preflight.as_ref().expect("preflight outcome").status,
        PreflightStatus::Failed
    );
    let store_check2 = fx2.open_store();
    assert_eq!(
        store_check2
            .count_file_changes_in_phase(&ws2, "prepared")
            .expect("zero prepared after fail commit"),
        0
    );
    let failed_cid = &gw_fail
        .journal()
        .entries()
        .last()
        .expect("failed batch entry")
        .change_id;
    assert_eq!(
        store_check2
            .get_file_change_status(failed_cid)
            .expect("query failed file_change status"),
        Some(("applied".to_owned(), "failed".to_owned()))
    );
}
#[test]
fn round3_two_hop_dangling_symlink_gw_write_rejected() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_nonexistent_dir");
    let outside_sub = outside_dir.join("sub");
    fs::create_dir_all(&outside_sub).expect("create temp dirs to construct dangling chain");

    let escape_dir = fx.workspace_root.join("escape_dir");
    let chain = fx.workspace_root.join("chain");
    if let Err(reason) = create_dir_link_or_junction(&escape_dir, &outside_dir) {
        eprintln!("skip round3_two_hop_dangling_symlink_gw_write_rejected (escape_dir): {reason}");
        return;
    }
    if let Err(reason) = create_dir_link_or_junction(&chain, &escape_dir.join("sub")) {
        eprintln!("skip round3_two_hop_dangling_symlink_gw_write_rejected (chain): {reason}");
        return;
    }

    // 删除目标目录，构成两跳悬挂软链：chain -> escape_dir/sub -> outside_nonexistent_dir/sub。
    fs::remove_dir(&outside_sub).expect("remove outside_sub");
    fs::remove_dir(&outside_dir).expect("remove outside_dir");

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let err = gw
        .write("chain/evil.txt", "pwned", WriteOptions::default())
        .expect_err("gw.write through two-hop dangling symlink must reject with PathEscape");
    assert!(matches!(err, ToolsError::PathEscape { .. }));
    assert!(
        !outside_dir.exists() && !outside_sub.exists(),
        "outside target directory must not be created through two-hop dangling symlink"
    );
}

#[test]
fn round3_relative_dotdot_after_symlink_not_collapsed_lexically() {
    let fx = TestFixture::new();
    let outside_dir = fx._tmp.path().join("outside_anchor_dir");
    fs::create_dir_all(&outside_dir).expect("create outside_anchor_dir");
    let hop1 = fx.workspace_root.join("hop1");
    if let Err(reason) = create_dir_link_or_junction(&hop1, &outside_dir) {
        eprintln!("skip round3_relative_dotdot_after_symlink_not_collapsed_lexically: {reason}");
        return;
    }

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let err = gw
        .write(
            "hop1/../outside_secret.txt",
            "escaped_via_dotdot",
            WriteOptions::default(),
        )
        .expect_err("hop1/../outside_secret.txt must expand hop1 before resolving '..'");
    assert!(matches!(err, ToolsError::PathEscape { .. }));
    assert!(
        !fx._tmp.path().join("outside_secret.txt").exists(),
        "physical '..' after symlink must not write outside workspace"
    );
}

#[test]
fn round3_preflight_missing_mod_submodule_not_failed() {
    let fx = TestFixture::new();
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let checker = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(
        SystemSyntaxToolRunner::default(),
    )));
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write(
        "src/lib.rs",
        "pub mod missing_sub;\npub fn ok() {}\n",
        WriteOptions::default(),
    )
    .expect("write lib.rs with uncreated submodule");

    let report = gw.commit_batch().expect("commit batch");
    let preflight = report.preflight.expect("preflight outcome present");
    assert_ne!(
        preflight.status,
        PreflightStatus::Failed,
        "valid lib.rs with 'pub mod missing_sub;' must not fail Tier 1 preflight: {preflight:?}"
    );
    assert!(report.squash_allowed);
    assert_eq!(report.rejection_code, None);
}

#[test]
fn round3_preflight_rust_2024_gen_syntax_not_failed() {
    let fx = TestFixture::new();
    fx.seed_file(
        "Cargo.toml",
        b"[package]\nname = \"r2024_gen\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    assert_eq!(
        detect_rust_edition(&fx.workspace_root, &fx.workspace_root.join("src/lib.rs")),
        "2024"
    );

    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let checker = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(
        SystemSyntaxToolRunner::default(),
    )));
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write(
        "src/lib.rs",
        "pub fn g() { let _ = gen { yield 1; }; }\n",
        WriteOptions::default(),
    )
    .expect("write Rust 2024 gen block");

    let report = gw.commit_batch().expect("commit batch");
    let preflight = report.preflight.expect("preflight outcome present");
    assert_ne!(
        preflight.status,
        PreflightStatus::Failed,
        "Rust 2024 'gen' block must not false-positive fail Tier 1: {preflight:?}"
    );
    assert!(report.squash_allowed);
    assert_eq!(report.rejection_code, None);
}

#[test]
fn unsupported_python_is_skipped_with_reason_not_tier2_success() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::ultra_saver(),
        Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(UnavailableSyntaxToolRunner))),
    );
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("broken.py", "def f()\n    pass\n", WriteOptions::default())
        .unwrap();
    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert_eq!(pf.tier1_status, PreflightStatus::Skipped);
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert!(pf
        .diagnostics
        .iter()
        .any(|d| d.message.contains("PRECHECK_SKIPPED")));
}

#[test]
fn default_preflight_persists_a_real_syntax_pass_without_a_compiler() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        store.clone(),
        HarnessFeatures::ultra_saver(),
    );
    gw.bootstrap_session().unwrap();
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("valid.json", r#"{"valid":true}"#, WriteOptions::default())
        .unwrap();
    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(pf.status, PreflightStatus::Passed);
    assert_eq!(pf.tier1_status, PreflightStatus::Passed);
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert!(report.squash_allowed);
    assert!(pf.diagnostics.is_empty());
    let id = &gw.journal().entries()[0].change_id;
    assert_eq!(
        store.get_file_change_status(id).unwrap(),
        Some(("applied".into(), "passed".into()))
    );

    // The direct gate and ToolGateway's thread-bounded gate report the same tiers.
    let direct = run_preflight_gate(
        &DefaultPreflightChecker,
        &fx.workspace_root,
        &[TouchedFile {
            path_display: "valid.json".into(),
            abs_path: fx.workspace_root.join("valid.json"),
            operation: ChangeOperation::Create,
        }],
        true,
        Duration::from_secs(1),
    );
    assert_eq!(
        (direct.status, direct.tier2_status),
        (pf.status, pf.tier2_status)
    );
}

#[test]
fn default_preflight_real_failure_is_not_hidden_by_a_later_unsupported_file() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::ultra_saver(),
    );
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("bad.json", "{]", WriteOptions::default()).unwrap();
    gw.write("notes.txt", "no checker", WriteOptions::default())
        .unwrap();

    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(
        (pf.status, pf.tier1_status),
        (PreflightStatus::Failed, PreflightStatus::Failed)
    );
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert_eq!(
        report.rejection_code,
        Some(RejectionCode::PreflightFailedNoSquash)
    );
    assert!(!report.squash_allowed);
    assert_eq!(pf.diagnostics.len(), 1);
    assert_eq!(pf.diagnostics[0].path.as_deref(), Some("bad.json"));
    assert_eq!(fx.read_disk("bad.json"), b"{]"); // existing policy: writes stay landed
}

#[test]
fn default_preflight_accepts_jsonc_and_bom_json_without_false_failure() {
    let fx = TestFixture::new();
    fx.seed_file(
        "tsconfig.json",
        b"{\n  // c\n  /* \"x\": , */\n  \"compilerOptions\": {\"strict\": true, \"p\": \"a//b,]\",},\n}\n",
    );
    fx.seed_file("bom.json", "\u{feff}{\"a\":1}".as_bytes());
    fx.seed_file("tsconfig.bad.json", b"{\n  // c\n  \"a\":\n}\n");
    fx.seed_file("empty_comma.json", b"{,}");
    let gate = |rel: &str| {
        run_preflight_gate(
            &DefaultPreflightChecker,
            &fx.workspace_root,
            &[TouchedFile {
                path_display: rel.to_owned(),
                abs_path: fx.workspace_root.join(rel),
                operation: ChangeOperation::Replace,
            }],
            false,
            Duration::from_secs(1),
        )
    };

    let jsonc = gate("tsconfig.json");
    assert_eq!(jsonc.tier1_status, PreflightStatus::Skipped, "{:?}", jsonc.diagnostics);
    assert!(jsonc.allow_squash);

    let bom = gate("bom.json");
    assert_eq!(bom.tier1_status, PreflightStatus::Passed, "{:?}", bom.diagnostics);

    let bad = gate("tsconfig.bad.json");
    assert_eq!(bad.tier1_status, PreflightStatus::Failed);
    assert_eq!(bad.diagnostics[0].line, Some(4));
    assert!(!bad.allow_squash);

    assert_eq!(gate("empty_comma.json").tier1_status, PreflightStatus::Failed);

    for invalid in [
        r#"{"compilerOptions": {}} /* unfinished"#,
        r#"{"n": 1/* note */2}"#,
        r#"{"key": tru/* note */e}"#,
        r#"{"list":[1, /* c */ ,]}"#,
        r#"{"list":[ /* c */ ,]}"#,
        "{\"key\":1} // comment\rinvalid",
    ] {
        fx.seed_file("tsconfig.test.json", invalid.as_bytes());
        let result = gate("tsconfig.test.json");
        assert_eq!(result.tier1_status, PreflightStatus::Failed, "{invalid}");
        assert!(!result.allow_squash, "{invalid}");
        assert!(!result.diagnostics.is_empty(), "{invalid}");
    }
    // Ordinary JSON consumers do not accept comments or dangling commas.
    fx.seed_file("package.json", br#"{"name":"demo",}"#);
    assert_eq!(gate("package.json").tier1_status, PreflightStatus::Failed);
}

#[test]
fn js_without_a_package_type_is_parsed_not_passed_unread() {
    let fx = TestFixture::new();
    fx.seed_file("package.json", br#"{"name":"demo"}"#);
    let runner = SystemSyntaxToolRunner::default();
    let check = |rel: &str, source: &str| {
        fx.seed_file(rel, source.as_bytes());
        runner.check_syntax(&fx.workspace_root, "js", &fx.workspace_root.join(rel))
    };
    if check("a.js", "const ok = 1;\n") == SyntaxToolOutcome::Unavailable {
        return;
    }

    let broken = "import x from './x.js';\nexport const y = ;\n";
    let bad = check("a.js", broken);
    assert!(
        matches!(&bad, SyntaxToolOutcome::Failed { line: Some(2), message } if message.contains("Unexpected token ';'")),
        "{bad:?}"
    );
    for source in [
        "export const a = 1;\n<<<<<<< HEAD\n",
        "const x = await f();\nexport { x\n",
        "var sloppy = 010;\nfunction f( {\n",
    ] {
        let got = check("a.js", source);
        assert!(
            matches!(got, SyntaxToolOutcome::Failed { .. }),
            "{source}: {got:?}"
        );
    }
    for source in [
        "import x from './missing.js';\nexport const y = x;\n",
        "const x = await f();\nexport { x };\n",
        "#!/usr/bin/env node\nvar sloppy = 010;\nif (sloppy) return;\n",
        "const s = `\nexport const y = ;\n`;\nreturn s;\n",
    ] {
        assert_eq!(check("a.js", source), SyntaxToolOutcome::Passed, "{source}");
    }
    // Bundlers take these in .js too. Node cannot check them, which does not make them broken.
    for source in [
        "import React from 'react';\nexport const A = () => <b>x</b>;\n",
        "// @flow\nimport type { T } from './t';\nexport const f = (x: T) => x;\n",
        "import { dec } from './dec';\n@dec\nexport class A {}\n",
    ] {
        assert_eq!(
            check("a.js", source),
            SyntaxToolOutcome::Skipped,
            "{source}"
        );
    }

    // The nearest package.json decides, and a declared type leaves the file to Node.
    fx.seed_file("package.json", br#"{"type":"module"}"#);
    fx.seed_file("lib/package.json", br#"{"name":"lib"}"#);
    for (rel, source) in [
        ("a.js", broken),
        ("a.js", "return 1;\n"),
        ("lib/a.js", broken),
    ] {
        let got = check(rel, source);
        assert!(
            matches!(got, SyntaxToolOutcome::Failed { .. }),
            "{rel}: {got:?}"
        );
    }
}

#[test]
fn default_preflight_does_not_pass_a_batch_with_a_missing_input() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::ultra_saver(),
    );
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("ok.json", "{}", WriteOptions::default()).unwrap();
    gw.write("gone.json", "[]", WriteOptions::default())
        .unwrap();
    fs::remove_file(fx.workspace_root.join("gone.json")).unwrap();

    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert_eq!(pf.tier1_status, PreflightStatus::Skipped);
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert!(report.squash_allowed);
}

#[test]
fn round3_preflight_missing_rustfmt_component_or_unavailable_returns_skipped() {
    assert_eq!(
        classify_rustfmt_output(
            false,
            "error: toolchain 'stable-x86_64-pc-windows-msvc' does not have the component 'rustfmt' for target 'x86_64-pc-windows-msvc'; 'rustfmt' is not installed"
        ),
        SyntaxToolOutcome::Skipped
    );

    struct MissingComponentRunner;
    impl SyntaxToolRunner for MissingComponentRunner {
        fn check_syntax(
            &self,
            _workspace_root: &Path,
            _ext_lower: &str,
            _file_path: &Path,
        ) -> SyntaxToolOutcome {
            classify_rustfmt_output(
                false,
                "error: the 'rustfmt' binary is not installed for this toolchain",
            )
        }
    }

    let fx = TestFixture::new();
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };

    // 1. 组件缺失 -> Tier 1 标 Skipped，允许 squash。
    let checker_missing = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(MissingComponentRunner)));
    let mut gw_missing = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        features.clone(),
        checker_missing,
    );
    gw_missing
        .begin_batch(BatchOptions::default())
        .expect("begin batch missing component");
    gw_missing
        .write("src/comp.rs", "pub fn x() {}\n", WriteOptions::default())
        .expect("write comp.rs");
    let rep_missing = gw_missing.commit_batch().expect("commit missing component");
    assert_eq!(
        rep_missing.preflight.as_ref().expect("outcome").status,
        PreflightStatus::Skipped
    );
    assert!(rep_missing.squash_allowed);

    // 2. 工具完全不可用（UnavailableSyntaxToolRunner）-> 无误报 Failed。
    let fx2 = TestFixture::new();
    let checker_unavail = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(
        UnavailableSyntaxToolRunner,
    )));
    let mut gw_unavail = ToolGateway::with_checker(
        &fx2.workspace_root,
        fx2.open_store(),
        features,
        checker_unavail,
    );
    gw_unavail
        .begin_batch(BatchOptions::default())
        .expect("begin batch unavailable");
    gw_unavail
        .write("src/unavail.rs", "pub fn x() {}\n", WriteOptions::default())
        .expect("write unavail.rs");
    let rep_unavail = gw_unavail.commit_batch().expect("commit unavailable");

    assert_ne!(
        rep_unavail.preflight.as_ref().expect("outcome").status,
        PreflightStatus::Failed
    );
    assert!(rep_unavail.squash_allowed);
}

#[test]
fn round3_preflight_subprocess_timeout_killed_and_marked_skipped() {
    struct SlowSubprocessRunner;
    impl SyntaxToolRunner for SlowSubprocessRunner {
        fn check_syntax(
            &self,
            _workspace_root: &Path,
            _ext_lower: &str,
            _file_path: &Path,
        ) -> SyntaxToolOutcome {
            #[cfg(windows)]
            let mut cmd = {
                let mut c = harness_process::command("ping");
                c.args(["-n", "6", "127.0.0.1"]);
                c
            };
            #[cfg(not(windows))]
            let mut cmd = {
                let mut c = harness_process::command("sleep");
                c.arg("5");
                c
            };
            let _ = &mut cmd;
            match run_command_with_timeout(cmd, None, Duration::from_millis(60)) {
                CommandExecOutcome::TimedOut => SyntaxToolOutcome::Skipped,
                CommandExecOutcome::Completed { status, stderr } => {
                    classify_rustfmt_output(status.success(), &stderr)
                }
                CommandExecOutcome::NotFound | CommandExecOutcome::SpawnFailed => {
                    SyntaxToolOutcome::Unavailable
                }
            }
        }
    }

    let fx = TestFixture::new();
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let checker = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(SlowSubprocessRunner)));
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write("src/slow.rs", "pub fn slow() {}\n", WriteOptions::default())
        .expect("write slow.rs");

    let start = std::time::Instant::now();
    let report = gw.commit_batch().expect("commit timed out preflight batch");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "timed out subprocess must be killed promptly"
    );
    assert_eq!(
        report.preflight.expect("preflight").status,
        PreflightStatus::Skipped
    );
    assert!(report.squash_allowed);
    assert_eq!(report.rejection_code, None);
}

#[test]
fn round3_preflight_dash_prefixed_filename_not_treated_as_option() {
    assert_eq!(
        safe_cli_path_arg(Path::new("-v.js")),
        PathBuf::from("./-v.js")
    );
    assert_eq!(
        safe_cli_path_arg(Path::new("--config-path=foo.js")),
        PathBuf::from("./--config-path=foo.js")
    );

    let fx = TestFixture::new();
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let runner = Arc::new(SystemSyntaxToolRunner::default());
    let checker = Arc::new(SyntaxPreflightChecker::with_runner(runner.clone()));
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write("-v.js", "const ok = 1;\n", WriteOptions::default())
        .expect("write -v.js");

    let report = gw.commit_batch().expect("commit -v.js");
    let preflight = report.preflight.expect("preflight outcome");
    assert_ne!(
        preflight.status,
        PreflightStatus::Failed,
        "valid '-v.js' must never be parsed as CLI flag or fail Tier 1: {preflight:?}"
    );
    assert!(report.squash_allowed);

    // 若系统安装有 node，确认合法 '-v.js' 明确 Passed 且非法 '-bad.js' 真实 SyntaxError 仍被检出 Failed。
    let direct_ok = runner.check_syntax(&fx.workspace_root, "js", &fx.workspace_root.join("-v.js"));
    if direct_ok != SyntaxToolOutcome::Unavailable {
        assert_eq!(direct_ok, SyntaxToolOutcome::Passed);
        fx.seed_file("-bad.js", b"const broken = (\n");
        let direct_bad =
            runner.check_syntax(&fx.workspace_root, "js", &fx.workspace_root.join("-bad.js"));
        assert!(matches!(direct_bad, SyntaxToolOutcome::Failed { .. }));
    }
}

#[test]
fn round3_force_write_pre_rename_cas_detects_external_create_and_overwrite() {
    let fx = TestFixture::new();

    // 1. 新增文件窗口期（写前快照为 None）：外部抢先创建并写入 "user_data" 后，CAS 必须拒写，不得无快照覆盖或回滚误删。
    let new_abs = fx.workspace_root.join("src/new.rs");
    fx.seed_file("src/new.rs", b"user_data");
    let create_race_err = atomic_write_bytes_cas(&new_abs, None, b"agent_v1")
        .expect_err("force write CAS with before=None must reject externally created file");
    assert_eq!(
        create_race_err.rejection_code(),
        Some(RejectionCode::StaleRevision)
    );
    assert_eq!(fx.read_disk("src/new.rs"), b"user_data");

    // 2. 已有文件在采样后被外部篡改：CAS 必须检出 STALE_REVISION，保留外部内容。
    fx.seed_file("src/old.rs", b"v1");
    let (v1_hash, _) = compute_blake3(b"v1");
    fx.seed_file("src/old.rs", b"external_user_edit");
    let overwrite_race_err = atomic_write_bytes_cas(&fx.workspace_root.join("src/old.rs"), Some(&v1_hash), b"agent_force")
        .expect_err("force write CAS must reject externally modified file");
    assert_eq!(
        overwrite_race_err.rejection_code(),
        Some(RejectionCode::StaleRevision)
    );
    assert_eq!(fx.read_disk("src/old.rs"), b"external_user_edit");

    // 3. 无外部并发冲突时，ToolGateway force:true 正常写入成功。
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    gw.write(
        "src/clean_force.rs",
        "pub fn clean_force() {}\n",
        WriteOptions {
            expected_rev: None,
            force: true,
        },
    )
    .expect("clean force write succeeds");
    assert_eq!(fx.read_disk("src/clean_force.rs"), b"pub fn clean_force() {}\n");
}

#[test]
fn round3_stale_revision_abort_cleans_prepared_in_memory_and_sqlite() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    fx.seed_file("src/a.rs", b"before_content");
    let wp = resolve_workspace_path(&fx.workspace_root, "src/a.rs").expect("resolve src/a.rs");
    let (before_hash, _) = compute_blake3(b"before_content");

    let mut journal = ChangeJournal::with_session(fx.open_store(), ws_id.clone(), sess_id);
    let idx = journal
        .prepare_change(None, &wp, ChangeOperation::Replace, Some(b"before_content"))
        .expect("insert prepared row");
    assert_eq!(journal.entries().len(), 1);
    assert_eq!(journal.entries()[idx].phase, ChangePhase::Prepared);
    assert_eq!(
        fx.open_store()
            .count_file_changes_in_phase(&ws_id, "prepared")
            .expect("count prepared before cas"),
        1
    );

    // 外部写入导致 rename 前置 CAS 返回 StaleRevision，中止并清理 prepared 记录。
    fx.seed_file("src/a.rs", b"concurrent_external_change");
    let err = atomic_write_bytes_cas(&wp.abs, Some(&before_hash), b"agent_after")
        .expect_err("CAS mismatch yields StaleRevision");
    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    journal.abort_prepared_change(idx);

    assert!(
        journal.entries().is_empty(),
        "aborted prepared entry must be removed from in-memory journal"
    );
    assert_eq!(
        fx.open_store()
            .count_file_changes_in_phase(&ws_id, "prepared")
            .expect("count prepared after abort"),
        0,
        "aborted prepared row must not remain in SQLite file_change"
    );
    assert_eq!(fx.read_disk("src/a.rs"), b"concurrent_external_change");
}

#[test]
fn round3_set_preflight_status_updates_sqlite_file_change_column() {
    fn verify_status(tier1: TierCheckResult, expected_col: &str) {
        let fx = TestFixture::new();
        let features = HarnessFeatures {
            enable_silent_preflight: true,
            ..Default::default()
        };
        let checker = Arc::new(FakePreflightChecker::new(tier1, TierCheckResult::Passed));
        let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
        let (ws_id, _sess_id) = gw.bootstrap_session().expect("bootstrap session");

        gw.begin_batch(BatchOptions::default()).expect("begin batch");
        gw.write(
            "src/status_sync.rs",
            "pub fn s() -> i32 { 42 }\n",
            WriteOptions::default(),
        )
        .expect("write file");

        let cid_before = gw.journal().entries().last().expect("entry before commit").change_id.clone();
        assert_eq!(
            fx.open_store()
                .get_file_change_status(&cid_before)
                .expect("status before commit"),
            Some(("applied".to_owned(), "not_run".to_owned()))
        );

        let _report = gw.commit_batch().expect("commit batch");
        let store = fx.open_store();
        assert_eq!(
            store
                .count_file_changes_in_phase(&ws_id, "prepared")
                .expect("zero prepared"),
            0
        );
        assert_eq!(
            store
                .get_file_change_status(&cid_before)
                .expect("status after commit"),
            Some(("applied".to_owned(), expected_col.to_owned()))
        );
    }

    verify_status(TierCheckResult::Passed, "passed");
    verify_status(TierCheckResult::TimedOut, "skipped");
    verify_status(
        TierCheckResult::Failed {
            diagnostics: vec![PreflightDiagnostic {
                tier: 1,
                path: Some("src/status_sync.rs".to_owned()),
                line: Some(1),
                message: "synthetic syntax failure".to_owned(),
            }],
        },
        "failed",
    );
}

#[test]
fn round4_stale_abort_emits_paired_abort_event_preserving_seq_continuity() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");

    fx.seed_file("src/abort_event.rs", b"before_v1");
    let wp = resolve_workspace_path(&fx.workspace_root, "src/abort_event.rs").expect("resolve");
    let (before_hash, _) = compute_blake3(b"before_v1");

    // 1. 准备变更（按 SPEC 1.4 写入 phase=prepared 的 file.change 事件并分配 prepared_gseq）。
    let mut journal = ChangeJournal::with_session(fx.open_store(), ws_id.clone(), sess_id.clone());
    let idx = journal
        .prepare_change(None, &wp, ChangeOperation::Replace, Some(b"before_v1"))
        .expect("prepare change");
    let aborted_cid = journal.entries()[idx].change_id.clone();

    // 2. 模拟外部并发篡改导致 rename 前置 CAS 检出 STALE_REVISION，随后调用 abort_prepared_change 中止。
    fx.seed_file("src/abort_event.rs", b"concurrent_external_v2");
    let cas_err = atomic_write_bytes_cas(&wp.abs, Some(&before_hash), b"agent_stale_write")
        .expect_err("CAS mismatch must fail");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    journal.abort_prepared_change(idx);

    assert!(journal.entries().is_empty());
    let store = fx.open_store();
    assert_eq!(
        store.count_file_changes_in_phase(&ws_id, "prepared").expect("zero prepared rows"),
        0
    );
    assert_eq!(
        store.get_file_change_status(&aborted_cid).expect("status"),
        None
    );

    // 3. 核实事件流：seq 严格连续无空洞，且原本的 prepared file.change 事件已有配对的 file.change.aborted 终止事件（无孤立 prepared 事件）。
    let events_mid = store.list_events(sess_id.as_str(), 0, 100).expect("list events");
    for (idx_ev, ev) in events_mid.iter().enumerate() {
        assert_eq!(
            ev.seq,
            (idx_ev as u64) + 1,
            "event stream seq must remain contiguous without gaps"
        );
    }
    let prep_ev = events_mid
        .iter()
        .find(|ev| {
            ev.event_type == "file.change"
                && ev.payload_json["change_id"] == aborted_cid.as_str()
                && ev.payload_json["phase"] == "prepared"
        })
        .expect("prepared file.change event exists per SPEC 1.4");
    let abort_ev = events_mid
        .iter()
        .find(|ev| {
            ev.event_type == "file.change.aborted"
                && ev.payload_json["change_id"] == aborted_cid.as_str()
        })
        .expect("STALE abort must emit paired file.change.aborted termination event");
    assert_eq!(abort_ev.payload_json["prepared_gseq"], prep_ev.gseq);
    assert_eq!(abort_ev.payload_json["aborted"], true);
    assert!(abort_ev.seq > prep_ev.seq);

    // 确认该 change_id 没有任何其他未闭合状态。
    let all_prepared_ids: Vec<&str> = events_mid
        .iter()
        .filter(|e| e.event_type == "file.change" && e.payload_json["phase"] == "prepared")
        .filter_map(|e| e.payload_json["change_id"].as_str())
        .collect();
    for cid in all_prepared_ids {
        let closed = events_mid.iter().any(|e| {
            e.payload_json["change_id"] == cid
                && ((e.event_type == "file.change"
                    && matches!(
                        e.payload_json["phase"].as_str(),
                        Some("applied" | "uncertain" | "restored")
                    ))
                    || e.event_type == "file.change.aborted")
        });
        assert!(closed, "prepared file.change {cid} must not remain orphaned in event stream");
    }

    // 4. 中止之后继续在同一会话做正常写入，seq 顺接递增、可正常转为 applied。
    gw.begin_batch(BatchOptions::default()).expect("begin follow-up batch");
    let fresh = gw.read("src/abort_event.rs", ReadOptions::default()).expect("re-read disk");
    gw.write(
        "src/abort_event.rs",
        "valid_followup\n",
        WriteOptions {
            expected_rev: Some(fresh.rev_short),
            force: false,
        },
    )
    .expect("followup write succeeds");
    gw.commit_batch().expect("commit followup");

    let events_final = store.list_events(sess_id.as_str(), 0, 100).expect("list final events");
    for (idx_ev, ev) in events_final.iter().enumerate() {
        assert_eq!(
            ev.seq,
            (idx_ev as u64) + 1,
            "event stream seq after followup write must stay contiguous"
        );
    }
}

#[test]
fn sync_file_tools_return_cancelled_early_when_token_already_cancelled() {
    let fx = TestFixture::new();
    fx.seed_file("src/a.rs", b"pub fn alpha() {}
");
    fx.seed_file("src/b.rs", b"pub fn beta() {}
");

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let token = CancelToken::new();
    token.cancel();

    let grep_err = grep_workspace_with_cancel(
        &fx.workspace_root,
        "alpha",
        GrepOptions::default(),
        Some(&token),
    )
    .expect_err("pre-cancelled grep must fail with Cancelled");
    assert!(matches!(grep_err, ToolsError::Cancelled(_)), "{grep_err:?}");

    let glob_err = glob_workspace_with_cancel(
        &fx.workspace_root,
        "**/*.rs",
        GlobOptions::default(),
        Some(&token),
    )
    .expect_err("pre-cancelled glob must fail with Cancelled");
    assert!(matches!(glob_err, ToolsError::Cancelled(_)), "{glob_err:?}");

    let read_err = read_file_with_cancel(
        &fx.workspace_root,
        "src/a.rs",
        ReadOptions::default(),
        Some(&token),
    )
    .expect_err("pre-cancelled read must fail with Cancelled");
    assert!(matches!(read_err, ToolsError::Cancelled(_)), "{read_err:?}");

    for (tool, args) in [
        ("h.grep", json!({ "pattern": "alpha" })),
        ("h.glob", json!({ "pattern": "**/*.rs" })),
        ("h.read", json!({ "path": "src/a.rs" })),
    ] {
        let err = gw
            .call_tool_with_cancel(tool, args, Some(token.clone()))
            .expect_err("gateway call with cancelled token must fail");
        assert!(matches!(err, ToolsError::Cancelled(_)), "{tool}: {err:?}");
    }
}



// 两次真正的新进程复用同一 store，计数器归零也不能撞持久事件 ID。
// Two fresh processes reuse one store; reset counters must not collide with durable event IDs.
#[test]
fn r2_write_child_process(){
    let Ok(root)=std::env::var("HARNESS_R2_CHILD_ROOT") else{return;};
    let store=Store::open(StoreConfig::new(Path::new(&root).join("store"))).unwrap();
    let mut gateway=ToolGateway::new(Path::new(&root).join("workspace"),store,HarnessFeatures::vanilla_classic());
    gateway.attach_session(harness_types::WorkspaceId::new(std::env::var("HARNESS_R2_WS").unwrap()),harness_types::SessionId::new(std::env::var("HARNESS_R2_SID").unwrap()));
    let revision=fs::read(Path::new(&root).join("workspace/restart.txt")).ok().map(|bytes|compute_blake3(&bytes).0);
    gateway.write("restart.txt",&std::env::var("HARNESS_R2_CONTENT").unwrap(),WriteOptions{expected_rev:revision,force:false}).unwrap();
}
#[test]
fn r2_writes_survive_service_process_restart_without_event_id_conflict(){
    let f=TestFixture::new();let store=f.open_store();let mut gateway=ToolGateway::new(f.workspace_root.clone(),store,HarnessFeatures::vanilla_classic());let(ws,sid)=gateway.bootstrap_session().unwrap();drop(gateway);
    for content in ["first","second"] {
        let result=harness_process::command(std::env::current_exe().unwrap()).args(["--exact","r2_write_child_process","--nocapture"]).env("HARNESS_R2_CHILD_ROOT",f._tmp.path()).env("HARNESS_R2_WS",ws.as_str()).env("HARNESS_R2_SID",sid.as_str()).env("HARNESS_R2_CONTENT",content).output().unwrap();
        assert!(result.status.success(),"{}",String::from_utf8_lossy(&result.stderr));
    }
    assert_eq!(f.read_disk("restart.txt"),b"second");let store=f.open_store();let rows:i64=store.read_with(|c|Ok(c.query_row("SELECT COUNT(*) FROM file_change",[],|r|r.get(0))?)).unwrap();assert_eq!(rows,2);
}

#[test]
fn r2_tool_storage_errors_explain_next_step_without_raw_database_details(){
    let error=ToolsError::Store(harness_store::StoreError::Io(std::io::Error::other("UNIQUE constraint failed: event.id")));
    let shown=error.to_string();assert!(!shown.contains("UNIQUE"));assert!(!shown.contains("event.id"));assert!(shown.contains("重试"));assert!(format!("{error:?}").contains("UNIQUE"));
}
// Keep a test-side ledger even after SQL rows are truncated; MAX(live IDs) is not enough.
#[test]
fn r2_uuidv7_reopen_rollback_and_truncation_never_reuse_historical_ids() {
    use std::collections::BTreeSet;
    fn newly_persisted(store: &Store, after: i64) -> (i64, Vec<String>) {
        store.read_with(|c| {
            let high = c.query_row("SELECT COALESCE(MAX(gseq),0) FROM event", [], |r| r.get(0))?;
            let mut q = c.prepare("SELECT event_id FROM event WHERE gseq>?1 UNION ALL SELECT id FROM file_change WHERE prepared_gseq>?1")?;
            let rows = q.query_map([after], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok((high, rows))
        }).unwrap()
    }
    let f = TestFixture::new();
    let store = f.open_store();
    let mut gateway = ToolGateway::new(f.workspace_root.clone(), store.clone(), HarnessFeatures::vanilla_classic());
    let (ws, sid) = gateway.bootstrap_session().unwrap();
    let (mut high, initial) = newly_persisted(&store, 0);
    let mut history: BTreeSet<_> = initial.into_iter().collect();
    drop(gateway);
    store.shutdown().unwrap();
    drop(store);
    for round in 0..4 {
        // A fresh process opens and closes the very same database on every allocation.
        let output = harness_process::command(std::env::current_exe().unwrap())
            .args(["--exact", "r2_write_child_process", "--nocapture"])
            .env("HARNESS_R2_CHILD_ROOT", f._tmp.path())
            .env("HARNESS_R2_WS", ws.as_str()).env("HARNESS_R2_SID", sid.as_str())
            .env("HARNESS_R2_CONTENT", format!("round {round}"))
            .output().unwrap();
        assert!(output.status.success(), "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let store = f.open_store();
        let (next, ids) = newly_persisted(&store, high);
        assert_eq!(ids.len(), 3, "prepared event + applied event + change ID");
        for id in ids { assert!(history.insert(id), "new ID must never have appeared in any historical round"); }
        high = next;
        if round == 1 {
            let mut gateway = ToolGateway::new(f.workspace_root.clone(), store.clone(), HarnessFeatures::vanilla_classic());
            gateway.attach_session(ws.clone(), sid.clone());
            gateway.begin_batch(BatchOptions::default()).unwrap();
            gateway.write("rolled-back.txt", "abandoned", WriteOptions::default()).unwrap();
            assert!(gateway.rollback_batch().unwrap().all_restored);
            assert!(!f.workspace_root.join("rolled-back.txt").exists());
            let (next, ids) = newly_persisted(&store, high);
            assert!(ids.len() >= 4, "rollback allocates its own persistent audit ID");
            for id in ids { assert!(history.insert(id), "rollback must not reuse a historical ID"); }
            high = next;
            drop(gateway);
            // Deliberately remove live file audit rows as a harsher event-truncation case;
            // the in-memory test ledger retains every removed ID, like jobs/provider history.
            store.write_with(|tx, _| {
                tx.execute("DELETE FROM file_change", [])?;
                tx.execute("DELETE FROM event_blob WHERE event_id IN (SELECT event_id FROM event WHERE type='file.change')", [])?;
                tx.execute("DELETE FROM event WHERE type='file.change'", [])?;
                Ok(())
            }).unwrap();
        }
        store.shutdown().unwrap();
    }
    assert!(history.len() >= 17);
}


/// 反斜杠路径、中文内容、CRLF 与 BOM：读、改、写都要逐字节保真。
/// Backslash paths, CJK content, CRLF and BOM must round-trip byte-for-byte.
#[cfg(windows)]
#[test]
fn large_host_read_keeps_both_ends_and_full_digest() {
    let fx = TestFixture::new();
    let text = format!("FIRST\n{}\nLAST", "文".repeat(80_000));
    fx.seed_file("large.txt", text.as_bytes());
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::balanced());
    let value = gw.call_tool("h.read", serde_json::json!({"path":"large.txt"})).unwrap();
    let content = value["content"].as_str().unwrap();
    assert!(content.starts_with("FIRST") && content.ends_with("LAST"));
    assert!(content.chars().count() <= 32768 && !content.contains('�'));
    assert_eq!(value["output_truncated"], true);
    assert_eq!(value["blake3"], compute_blake3(text.as_bytes()).0);
    assert_eq!(value["total_lines"], 3);
}

/// A clipped read still carries the file's real revision, so writing it back whole used to delete the middle.
#[test]
fn write_refuses_a_clipped_read_while_edits_and_full_reads_keep_working() {
    let fx = TestFixture::new();
    let text = (0..6000).map(|i| format!("line {i}\n")).collect::<String>();
    fx.seed_file("big.txt", text.as_bytes());
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::balanced(),
    );
    gw.bootstrap_session().unwrap();
    let clipped = gw
        .call_tool("h.read", json!({ "path": "big.txt" }))
        .unwrap();
    assert_eq!(clipped["output_truncated"], true);
    let rev = clipped["rev_short"].as_str().unwrap();
    let body = clipped["content"]
        .as_str()
        .unwrap()
        .replace("line 3\n", "changed 3\n");
    for args in [
        json!({ "path": "big.txt", "content": body, "expected_rev": rev }),
        json!({ "path": "big.txt", "content": body, "force": true }),
        json!({ "path": "big.txt", "content": body.replace('\n', "\r\n"), "expected_rev": rev }),
        json!({ "path": "copy.txt", "content": body }),
    ] {
        let err = gw
            .call_tool("h.write", args)
            .map(|_| ())
            .expect_err("a clipped read must not replace a file")
            .to_string();
        assert!(
            err.contains("h.edit") && err.contains("force: true"),
            "{err}"
        );
    }
    assert_eq!(fx.read_disk("big.txt"), text.as_bytes());
    assert!(!fx.workspace_root.join("copy.txt").exists());

    // The same revision still anchors a local edit, and a complete read can be written back.
    gw.call_tool(
        "h.edit",
        json!({ "path": "big.txt", "expected_rev": rev,
        "edits": [{ "start": 4, "end": 4, "old_anchor": "line 3", "new_text": "changed 3" }] }),
    )
    .unwrap();
    let full = gw
        .call_tool("h.read", json!({ "path": "big.txt", "force": true }))
        .unwrap();
    let body = full["content"]
        .as_str()
        .unwrap()
        .replace("line 5999\n", "last\n");
    gw.call_tool(
        "h.write",
        json!({ "path": "big.txt", "content": body, "expected_rev": full["rev_short"] }),
    )
    .unwrap();
    assert_eq!(
        fx.read_disk("big.txt"),
        text.replace("line 3\n", "changed 3\n")
            .replace("line 5999\n", "last\n")
            .as_bytes()
    );
}

/// Shell output uses a generic marker: fine in a log, not in place of a file read through the shell.
#[test]
fn clipped_shell_output_may_be_saved_as_a_log_but_not_over_a_file_by_revision() {
    let fx = TestFixture::new();
    fx.seed_file("src/app.rs", b"fn a() {}\nfn b() {}\nfn c() {}\n");
    let mut gw = ToolGateway::new(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::balanced(),
    );
    gw.bootstrap_session().unwrap();
    let clipped = format!(
        "fn a() {{}}{}fn c() {{}}\n",
        harness_tools::output_limit::MARK
    );
    let rev = gw
        .read("src/app.rs", ReadOptions::default())
        .unwrap()
        .rev_short;
    let err = gw
        .call_tool(
            "h.write",
            json!({ "path": "src/app.rs", "content": clipped, "expected_rev": rev }),
        )
        .unwrap_err();
    assert!(err.to_string().contains("force: true"), "{err}");

    // New log, overwritten log, and a log that already holds the marker all stay possible.
    gw.call_tool("h.write", json!({ "path": "run.log", "content": clipped }))
        .unwrap();
    let rev = gw
        .read("run.log", ReadOptions::default())
        .unwrap()
        .rev_short;
    gw.call_tool(
        "h.write",
        json!({ "path": "run.log", "content": format!("again\n{clipped}"), "expected_rev": rev }),
    )
    .unwrap();
    fx.seed_file("old.log", b"short\n");
    gw.call_tool(
        "h.write",
        json!({ "path": "old.log", "content": clipped, "force": true }),
    )
    .unwrap();
}

#[test]
fn gbk_and_utf16_edits_keep_encoding_and_crlf() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::balanced());
    gw.bootstrap_session().unwrap();
    for (i, bytes) in [b"\xd6\xd0\xce\xc4\r\n".to_vec(),
        b"\xff\xfe\x2d\x4e\x87\x65\r\0\n\0".to_vec(), b"\xfe\xff\x4e\x2d\x65\x87\0\r\0\n".to_vec(),
        "中文\r\n".as_bytes().to_vec()].into_iter().enumerate() {
        let path = format!("example{i}.txt");
        fx.seed_file(&path, &bytes);
        let read = gw.read(&path, ReadOptions::default()).unwrap();
        assert_eq!(read.content, "中文\r\n");
        gw.edit(&path, vec![EditHunk { start:1, end:1, old_anchor:"中文".into(), new_text:"中文\n中文".into() }], &read.rev_short).unwrap();
        let skip = if i == 1 || i == 2 { 2 } else { 0 };
        assert_eq!(fx.read_disk(&path), [&bytes[..], &bytes[skip..]].concat());
        let matches = gw.grep("中文", GrepOptions { path: Some(path.clone()), ..Default::default() }).unwrap();
        assert_eq!(matches.returned_count, 2);
        let rev = gw.read(&path, ReadOptions::default()).unwrap().rev_short;
        gw.write(&path, "中文\n", WriteOptions { expected_rev: Some(rev), ..Default::default() }).unwrap();
        assert_eq!(fx.read_disk(&path), bytes);
    }
}

#[test]
fn backslash_path_cjk_crlf_and_bom_round_trip() {
    let fx = TestFixture::new();
    let bom_crlf = "\u{feff}// 说明：中文注释\r\nfn 值() -> i32 {\r\n    10\r\n}\r\n";
    fx.seed_file("src/nested/中文.rs", bom_crlf.as_bytes());

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::balanced());
    let _ = gw.bootstrap_session().expect("bootstrap session");

    // 反斜杠路径与正斜杠路径指向同一文件、同一修订号。
    let fwd = gw.read("src/nested/中文.rs", ReadOptions::default()).expect("read fwd");
    let back = gw.read(r"src\nested\中文.rs", ReadOptions::default()).expect("read backslash");
    assert_eq!(fwd.rev_short, back.rev_short);
    assert_eq!(fwd.numbered_content, back.numbered_content);
    assert_eq!(fwd.total_lines, 4);
    assert!(fwd.numbered_content.contains("说明：中文注释"));

    // 用反斜杠路径编辑：BOM 与 CRLF 必须保留。
    let _edit = gw
        .edit(
            r"src\nested\中文.rs",
            vec![EditHunk {
                start: 3,
                end: 3,
                old_anchor: "    10".to_owned(),
                new_text: "    42".to_owned(),
            }],
            &back.rev_short,
        )
        .expect("edit via backslash path");
    let after = fx.read_disk("src/nested/中文.rs");
    assert_eq!(
        after,
        "\u{feff}// 说明：中文注释\r\nfn 值() -> i32 {\r\n    42\r\n}\r\n".as_bytes()
    );

    // 反斜杠路径新建中文文件，写入内容逐字节落盘。
    gw.write(r"src\nested\新建.txt", "第一行\r\n第二行\r\n", WriteOptions::default())
        .expect("write via backslash path");
    assert_eq!(fx.read_disk("src/nested/新建.txt"), "第一行\r\n第二行\r\n".as_bytes());
}

#[test]
fn keeper_run_code_restores_beside_live_batch_and_shares_write_lease() {
    let fx = TestFixture::new();
    let mut front = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let foreground = front.begin_batch(BatchOptions::default()).unwrap();
    front.write("front.txt", "foreground", WriteOptions::default()).unwrap();
    let mut keeper = front.fork_for_keeper(front.features().clone());
    let restored = foreground + 1;
    keeper.restore_hot_empty_batch(restored, (
        harness_types::JobId::new("keeper-job"), harness_types::RunId::new("keeper-run"),
    )).unwrap();
    assert_eq!(keeper.hot_empty_batch(), Some(restored));
    let lease = front.try_acquire_write_lease().unwrap();
    let err = keeper.write("keeper.txt", "background", WriteOptions::default()).unwrap_err();
    assert_eq!(err.rejection_code(), Some(RejectionCode::WorkspaceLocked));
    drop(lease);
    keeper.write("keeper.txt", "background", WriteOptions::default()).unwrap();
    let report = keeper.commit_batch().unwrap();
    assert_eq!(report.batch_id, restored);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].path, "keeper.txt");
    let report = front.commit_batch().unwrap();
    assert_eq!(report.batch_id, foreground);
    assert_eq!(report.changes.len(), 1);
    assert_eq!(report.changes[0].path, "front.txt");
}

#[test]
fn hot_run_code_handoff_requires_an_empty_non_squash_batch() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut old = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::default());
    let empty = old.begin_batch(BatchOptions { squash_transaction: false, ..BatchOptions::with_two_tier() }).unwrap();
    assert_eq!(old.hot_empty_batch(), Some(empty));
    old.write("src/new.rs", "fn example() {}\n", WriteOptions::default()).unwrap();
    assert_eq!(old.hot_empty_batch(), None, "even a completed write is pending batch settlement");
    old.rollback_batch().unwrap();
    old.begin_batch(BatchOptions { squash_transaction: true, ..BatchOptions::default() }).unwrap();
    assert_eq!(old.hot_empty_batch(), None, "explicit squash is never reattached");
    old.rollback_batch().unwrap();

    let mut next = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    next.restore_hot_empty_batch(empty, (harness_types::JobId::new("original-job"), harness_types::RunId::new("original-run"))).unwrap();
    assert_eq!(next.hot_empty_batch(), Some(empty));
    let report = next.commit_batch().unwrap();
    assert_eq!(report.batch_id, empty);
    assert!(!report.squash_allowed);
}

// PATH_ESCAPE 错误信息带工作区根与建议，错误码类型不变。
// PATH_ESCAPE message carries workspace root and a hint; variant unchanged.
#[test]
fn path_escape_message_has_workspace_root_and_hint() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    for bad in ["../outside.txt", "/tmp/claude-0/x/scratchpad/a.txt"] {
        let err = gw
            .read(bad, ReadOptions::default())
            .expect_err("escape must fail");
        assert!(matches!(err, ToolsError::PathEscape { .. }), "{bad}");
        let msg = err.to_string();
        assert!(msg.contains("path escapes workspace root"), "{msg}");
        assert!(msg.contains("workspace root:"), "{msg}");
        assert!(msg.contains("./.tmp/"), "{msg}");
        assert!(msg.contains("h.bash"), "{msg}");
    }
}

#[test]
fn mixed_preflight_persists_independent_results_without_weakening_the_gate() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::ultra_saver());
    gw.bootstrap_session().unwrap();
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    for (path, text) in [("ok.json", "{}"), ("notes.md", "# notes"), ("bad.json", "{")] {
        gw.write(path, text, WriteOptions::default()).unwrap();
    }
    let report = gw.commit_batch().unwrap();
    assert!(!report.squash_allowed);
    assert_eq!(report.preflight.unwrap().status, PreflightStatus::Failed);
    assert_eq!(report.diagnostics.len(), 1);
    assert_eq!(report.diagnostics[0].path.as_deref(), Some("bad.json"));
    let entries = gw.journal().entries();
    assert_eq!(entries.len(), 3);
    let store = fx.open_store();
    for (entry, status) in entries.iter().zip([
        PreflightStatus::Passed, PreflightStatus::Skipped, PreflightStatus::Failed
    ]) {
        assert_eq!(entry.preflight_status, status);
        assert_eq!(store.get_file_change_status(&entry.change_id).unwrap(),
            Some(("applied".to_owned(), status.as_str().to_owned())));
    }
}

#[derive(Default)]
struct ChecksSeen {
    running: usize,
    most_at_once: usize,
    finished: Vec<String>,
}

/// Calls every file broken. `0.rs` only finishes once `first_waits_for` has, or after two seconds.
struct BrokenFiles {
    first_waits_for: &'static str,
    seen: Mutex<ChecksSeen>,
    changed: Condvar,
}

impl SyntaxToolRunner for BrokenFiles {
    fn check_syntax(&self, _root: &Path, _ext: &str, file: &Path) -> SyntaxToolOutcome {
        let name = file.file_name().unwrap().to_str().unwrap().to_owned();
        let mut seen = self.seen.lock().unwrap();
        seen.running += 1;
        seen.most_at_once = seen.most_at_once.max(seen.running);
        // The others stay just long enough to pile up.
        let first = name == "0.rs";
        let limit = Duration::from_millis(if first { 2000 } else { 30 });
        let (mut seen, _) = self
            .changed
            .wait_timeout_while(seen, limit, |seen| {
                !first
                    || !seen
                        .finished
                        .iter()
                        .any(|done| done == self.first_waits_for)
            })
            .unwrap();
        seen.running -= 1;
        seen.finished.push(name);
        self.changed.notify_all();
        SyntaxToolOutcome::Failed {
            line: Some(1),
            message: "broken".to_owned(),
        }
    }
}

fn check_broken_files(
    count: usize,
    first_waits_for: &'static str,
    tier1_timeout: Duration,
) -> (usize, Vec<String>, Vec<PreflightStatus>, bool) {
    let fx = TestFixture::new();
    let runner = Arc::new(BrokenFiles {
        first_waits_for,
        seen: Default::default(),
        changed: Condvar::new(),
    });
    let features = HarnessFeatures {
        enable_silent_preflight: true,
        ..Default::default()
    };
    let checker = SyntaxPreflightChecker::with_runner(runner.clone());
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        features,
        Arc::new(checker),
    );
    gw.begin_batch(BatchOptions {
        tier1_timeout,
        ..Default::default()
    })
    .unwrap();
    for index in 0..count {
        gw.write(
            &format!("{index}.rs"),
            "pub fn f() {\n",
            WriteOptions::default(),
        )
        .unwrap();
    }
    let report = gw.commit_batch().unwrap();
    let most_at_once = runner.seen.lock().unwrap().most_at_once;
    let reported = report
        .diagnostics
        .iter()
        .filter_map(|found| found.path.clone())
        .collect();
    let statuses = gw
        .journal()
        .entries()
        .iter()
        .map(|entry| entry.preflight_status)
        .collect();
    (most_at_once, reported, statuses, report.squash_allowed)
}

#[test]
fn preflight_checks_a_few_files_at_once_and_reports_them_in_order() {
    let (most_at_once, reported, statuses, squash_allowed) =
        check_broken_files(8, "1.rs", Duration::from_secs(20));
    assert!(
        (2..=4).contains(&most_at_once),
        "{most_at_once} checks ran at once"
    );
    assert_eq!(
        reported,
        (0..8)
            .map(|index| format!("{index}.rs"))
            .collect::<Vec<_>>()
    );
    assert_eq!(statuses, [PreflightStatus::Failed; 8]);
    assert!(!squash_allowed);
}

#[test]
fn preflight_that_times_out_on_one_file_still_reports_the_others() {
    let (_, reported, statuses, squash_allowed) =
        check_broken_files(4, "nothing", Duration::from_secs(1));
    assert_eq!(reported, ["1.rs", "2.rs", "3.rs"]);
    let failed = PreflightStatus::Failed;
    assert_eq!(statuses, [PreflightStatus::Skipped, failed, failed, failed]);
    assert!(!squash_allowed);
}

#[test]
fn native_python_and_typescript_syntax_checks_parse_without_running_files() {
    let fx = TestFixture::new();
    for (ext, good, bad) in [
        ("py", "raise RuntimeError('not executed')\n", "def broken(:\n"),
        ("ts", "enum T { One, Two }; const x: T = T.One; throw new Error('not run');", "const x: number = ;"),
    ] {
        let check = |text: &str| {
            let rel = format!("src/fixture.{ext}");
            fx.seed_file(&rel, text.as_bytes());
            let file = TouchedFile { abs_path: fx.workspace_root.join(&rel), path_display: rel, operation: ChangeOperation::Replace };
            run_preflight_gate(&DefaultPreflightChecker, &fx.workspace_root, &[file], false, Duration::from_secs(5))
        };
        let valid = check(good);
        let invalid = check(bad);
        assert_ne!(valid.status, PreflightStatus::Failed);
        if valid.status == PreflightStatus::Passed {
            assert_eq!(invalid.status, PreflightStatus::Failed, "{ext}: {invalid:?}");
            assert!(!invalid.allow_squash);
        } else {
            assert_eq!(invalid.status, PreflightStatus::Skipped);
        }
    }
}
