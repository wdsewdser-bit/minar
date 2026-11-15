//! W04 黄金契约测试：ToolGateway、h.read/grep/edit/write、BLAKE3 快照回滚、
//! 乐观并发 STALE_REVISION、外部修改防覆盖、以及批次级双层静默预检门禁。
//! W04 Golden Contract Tests: ToolGateway, h.read/grep/edit/write, BLAKE3 snapshot rollback,
//! optimistic concurrency STALE_REVISION, external-edit preservation, and two-tier preflight gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harness_store::{Store, StoreConfig};
use harness_tools::files::atomic_write_bytes_cas;
use harness_tools::{
    compute_blake3, run_preflight_gate, BatchOptions, ChangeOperation, ChangePhase,
    DefaultPreflightChecker, EditHunk, GrepOptions, PreflightChecker, PreflightDiagnostic,
    PreflightStatus, ReadOptions, SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner,
    TierCheckResult, ToolGateway, ToolsError, TouchedFile, UnavailableSyntaxToolRunner,
    WriteOptions,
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
            },
        )
        .expect("grep workspace");

    assert_eq!(res.total_matches, 2);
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
    assert_eq!(truncated_res.total_matches, 1);
    assert!(truncated_res.truncated);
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

    // 2) 目标在第 8 行，但调用方传 [1, 3] -> 绝不模糊搜索全文，直接 ANCHOR_MISMATCH
    let miss_err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk {
                start: 1,
                end: 3,
                old_anchor: "unique_target();".to_owned(),
                new_text: "other();".to_owned(),
            }],
            &rev,
        )
        .expect_err("out-of-range anchor must fail without fuzzy search");
    assert_eq!(miss_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    assert_eq!(miss_err.rejection_detail().unwrap()["match_count"], 0);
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
        fn check_syntax(&self, ext_lower: &str, _file_path: &Path) -> SyntaxToolOutcome {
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
        &default_checker,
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
                let status = std::process::Command::new("cmd")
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
                old_anchor: "only1".to_owned(),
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
    let cas_err = atomic_write_bytes_cas(&abs, Some(&v1_hash), false, b"v3")
        .expect_err("pre-rename CAS mismatch must reject");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/cas.txt"), b"v2");
}
