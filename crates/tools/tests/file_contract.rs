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
use harness_tools::{
    compute_blake3, BatchOptions, ChangeOperation, EditHunk, GrepOptions, PreflightChecker,
    PreflightDiagnostic, PreflightStatus, ReadOptions, TierCheckResult, ToolGateway, ToolsError,
    TouchedFile, WriteOptions,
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
    fx.seed_file("src/nested/mod.rs", b"pub fn gamma_item() {}\n");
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
