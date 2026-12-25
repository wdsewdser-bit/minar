use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::checker::SyntaxPreflightChecker;
use super::command::{run_command_until, CommandExecOutcome};
use super::compile::{parse_cargo_short_diagnostics, parse_tsc_diagnostics};
use super::syntax::{SyntaxCheck, SyntaxToolOutcome, SyntaxToolRunner};
use super::{run_preflight_gate, FileResults, PreflightChecker, PreflightStatus, TouchedFile};
use crate::journal::ChangeOperation;

#[test]
fn a_check_that_runs_out_of_time_ends_its_tool_and_its_thread() {
    /// A check that takes far longer than every limit, and says whether it began and whether it still runs.
    #[derive(Clone, Default)]
    struct SlowRunner {
        began: Arc<AtomicBool>,
        running: Arc<AtomicBool>,
    }
    impl SlowRunner {
        fn wait_until_idle(&self) -> bool {
            let deadline = Instant::now() + Duration::from_secs(15);
            while self.running.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            !self.running.load(Ordering::Acquire)
        }
    }
    impl SyntaxToolRunner for SlowRunner {
        fn check_syntax(&self, check: &SyntaxCheck) -> SyntaxToolOutcome {
            struct Running(Arc<AtomicBool>);
            impl Drop for Running {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            self.running.store(true, Ordering::Release);
            let _running = Running(Arc::clone(&self.running));
            self.began.store(true, Ordering::Release);
            #[cfg(windows)]
            let cmd = {
                let mut c = harness_process::command("ping");
                c.args(["-n", "30", "127.0.0.1"]);
                c
            };
            #[cfg(not(windows))]
            let cmd = {
                let mut c = harness_process::command("sleep");
                c.arg("30");
                c
            };
            match run_command_until(cmd, None, check.deadline, check.cancel) {
                CommandExecOutcome::TimedOut => SyntaxToolOutcome::Skipped,
                _ => SyntaxToolOutcome::Passed,
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("slow.rs");
    std::fs::write(&file, "pub fn ok() {}\n").unwrap();
    let touched =
        vec![TouchedFile { path_display: "slow.rs".into(), abs_path: file, operation: ChangeOperation::Create }];

    // On a busy machine the time can be up before the check begins, which proves nothing: then it gets more.
    for timeout in [Duration::from_millis(500), Duration::from_secs(5), Duration::from_secs(20)] {
        let runner = SlowRunner::default();
        let checker: Arc<dyn PreflightChecker> =
            Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(runner.clone())));
        let started = Instant::now();
        let outcome = run_preflight_gate(&checker, dir.path(), &touched, timeout, false, Duration::ZERO);
        assert_eq!(outcome.status, PreflightStatus::Skipped);
        assert!(started.elapsed() < timeout + Duration::from_secs(5), "timeout took {:?}", started.elapsed());
        if runner.began.load(Ordering::Acquire) {
            assert!(runner.wait_until_idle(), "the tool and its thread must end with the time of the check");
            return;
        }
    }
    panic!("the check never began");
}

#[test]
fn tier2_parsers_and_opt_in_cargo_check_compile_preflight() {
    let cargo_out = "\
src\\lib.rs:3:12: warning: unused variable
src\\lib.rs:12:5: error[E0308]: mismatched types
C:\\proj\\src\\main.rs:8:1: error: expected `;`, found `}`
";
    let rust_diags = parse_cargo_short_diagnostics(cargo_out);
    assert_eq!(rust_diags.len(), 2);
    assert_eq!(rust_diags[0].tier, 2);
    assert_eq!(rust_diags[0].path.as_deref(), Some("src/lib.rs"));
    assert_eq!(rust_diags[0].line, Some(12));
    assert!(rust_diags[0].message.contains("E0308"));
    assert_eq!(rust_diags[1].path.as_deref(), Some("C:/proj/src/main.rs"));
    assert_eq!(rust_diags[1].line, Some(8));

    let tsc_out = "\
src\\app.ts(14,7): error TS2322: Type 'string' is not assignable to type 'number'.
src/util.ts:22:3 - error TS2304: Cannot find name 'missing'.
";
    let ts_diags = parse_tsc_diagnostics(tsc_out);
    assert_eq!(ts_diags.len(), 2);
    assert_eq!(ts_diags[0].tier, 2);
    assert_eq!(ts_diags[0].path.as_deref(), Some("src/app.ts"));
    assert_eq!(ts_diags[0].line, Some(14));
    assert!(ts_diags[0].message.contains("TS2322"));
    assert_eq!(ts_diags[1].path.as_deref(), Some("src/util.ts"));
    assert_eq!(ts_diags[1].line, Some(22));
    assert!(ts_diags[1].message.contains("TS2304"));

    // End-to-end opt-in Tier 2 compile preflight on a minimal standalone Rust crate.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"tier2_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let lib_rs = dir.path().join("src/lib.rs");
    std::fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();
    let touched = vec![TouchedFile {
        path_display: "src/lib.rs".into(),
        abs_path: lib_rs.clone(),
        operation: ChangeOperation::Create,
    }];

    let checker = SyntaxPreflightChecker {
        compile: true,
        cargo_target_dir: Some(dir.path().join("target")),
        ..Default::default()
    };
    let checker: Arc<dyn PreflightChecker> = Arc::new(checker);
    assert!(checker.has_tier2());
    let gate = || {
        let limit = Duration::from_secs(30);
        run_preflight_gate(&checker, dir.path(), &touched, limit, true, limit)
    };
    let ok = gate();
    assert_eq!(ok.tier2_status, PreflightStatus::Passed, "{ok:?}");
    assert!(ok.allow_squash);

    // Introduce a real Rust type error (syntactically valid for Tier 1, caught by Tier 2 cargo check).
    std::fs::write(&lib_rs, "pub fn add(a: i32, b: i32) -> i32 {\n    \"wrong\"\n}\n").unwrap();
    let fail = gate();
    assert_eq!(fail.tier2_status, PreflightStatus::Failed, "{fail:?}");
    assert_eq!(fail.status, PreflightStatus::Failed);
    assert!(!fail.allow_squash);
    assert!(fail.diagnostics.iter().any(|d| d.tier == 2 && d.message.contains("E0308")), "{:?}", fail.diagnostics);
}

#[test]
fn the_checker_of_a_batch_compiles_only_if_the_batch_or_the_checker_asks_for_it() {
    let has_tier2 = |compile: bool, batch: bool| {
        let checker = SyntaxPreflightChecker { compile, ..Default::default() };
        assert_eq!(checker.has_tier2(), compile);
        checker.for_batch(FileResults::default(), batch).unwrap().has_tier2()
    };
    assert!(!has_tier2(false, false));
    assert!(has_tier2(false, true));
    assert!(has_tier2(true, false));
}
