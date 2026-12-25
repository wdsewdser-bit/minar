use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::checker::SyntaxPreflightChecker;
use super::command::{run_command_until, CommandExecOutcome};
use super::compile::{compile_touched, parse_cargo_short_diagnostics, parse_tsc_diagnostics};
use super::syntax::{SyntaxCheck, SyntaxToolOutcome, SyntaxToolRunner};
use super::{
    broken_json_since, run_preflight_gate, FileResults, PreflightChecker, PreflightStatus, TierCheckResult, TierLimit,
    TouchedFile,
};
use crate::jobs::CancelToken;
use crate::journal::ChangeOperation;

fn half_a_minute() -> std::process::Command {
    let (program, args): (_, &[&str]) =
        if cfg!(windows) { ("ping", &["-n", "31", "127.0.0.1"]) } else { ("sleep", &["30"]) };
    let mut command = harness_process::command(program);
    command.args(args);
    command
}

#[test]
fn a_command_without_a_result_says_whether_it_was_missing_or_too_slow() {
    let run = |command, limit| run_command_until(command, None, Instant::now() + limit, &CancelToken::new());
    let slow = run(half_a_minute(), Duration::from_millis(80));
    assert!(matches!(slow, CommandExecOutcome::TimedOut), "{slow:?}");
    let missing = run(harness_process::command("no-program-has-this-name"), Duration::from_secs(60));
    assert!(matches!(missing, CommandExecOutcome::NotFound), "{missing:?}");
}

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
            match run_command_until(half_a_minute(), None, check.deadline, check.cancel) {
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

/// Neither a tool nor a whole checker has to know of the limit.
#[test]
fn an_answer_that_comes_too_late_is_no_pass_and_nobody_waits_for_it() {
    #[derive(Clone)]
    struct Late;
    impl SyntaxToolRunner for Late {
        fn check_syntax(&self, _: &SyntaxCheck) -> SyntaxToolOutcome {
            std::thread::sleep(Duration::from_secs(20));
            SyntaxToolOutcome::Passed
        }
    }
    impl PreflightChecker for Late {
        fn check_tier1(&self, _: &Path, _: &[TouchedFile], _: &TierLimit) -> TierCheckResult {
            std::thread::sleep(Duration::from_secs(20));
            TierCheckResult::Passed
        }
        fn check_tier2(&self, _: &Path, _: &[TouchedFile], _: &TierLimit) -> TierCheckResult {
            TierCheckResult::Passed
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.rs");
    std::fs::write(&file, "").unwrap();
    let touched = [TouchedFile { path_display: "a.rs".into(), abs_path: file, operation: ChangeOperation::Create }];
    let checkers: [Arc<dyn PreflightChecker>; 2] =
        [Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(Late))), Arc::new(Late)];
    for checker in checkers {
        let started = Instant::now();
        let outcome =
            run_preflight_gate(&checker, dir.path(), &touched, Duration::from_millis(50), false, Duration::ZERO);
        assert_eq!(outcome.status, PreflightStatus::Skipped);
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    }
}

#[test]
fn the_messages_of_cargo_and_tsc_are_read_with_file_and_line() {
    let cargo_out = "\
src\\lib.rs:3:12: warning: unused variable
src\\lib.rs:12:5: error[E0308]: mismatched types
build.rs:12:done: error: this names no place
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
}

#[test]
fn a_type_error_is_found_only_by_the_second_tier() {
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
        cargo_target_dir: Some(dir.path().join("build")),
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
    assert!(dir.path().join("build").is_dir(), "the output of the check goes where it is told");
    assert!(ok.allow_squash);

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

#[test]
fn a_typescript_project_is_checked_by_its_own_compiler() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("web");
    let bin = project.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(project.join("tsconfig.json"), "{}").unwrap();
    // It finds one error, which names its arguments, and fails only in the directory of the project; there it can also
    // fail without a word.
    if cfg!(windows) {
        let script = "@if exist quiet exit /b 2\r\n@echo src/a.ts(3,5): error TS2322: %*\r\n@if exist tsconfig.json exit /b 2\r\n";
        std::fs::write(bin.join("tsc.cmd"), script).unwrap();
    } else {
        // Written by another process: a file that this one still has open for writing cannot be run.
        let write = r#"printf '#!/bin/sh\n[ -f quiet ] && exit 2\necho "src/a.ts(3,5): error TS2322: $*"\n[ ! -f tsconfig.json ]\n' > "$0" && chmod 755 "$0""#;
        let status = harness_process::command("sh").args(["-c", write]).arg(bin.join("tsc")).status().unwrap();
        assert!(status.success());
    }
    let touched = |name: &str| TouchedFile {
        path_display: name.into(),
        abs_path: project.join(name),
        operation: ChangeOperation::Create,
    };
    let limit = TierLimit::new(Duration::from_secs(60));
    let checked = compile_touched(root.path(), &[touched("src/a.ts"), touched("src/b.tsx")], &limit, None);
    let TierCheckResult::Failed { diagnostics } = checked else { panic!("{checked:?}") };
    let [found] = &diagnostics[..] else { panic!("{diagnostics:?}") };
    assert_eq!((found.path.as_deref(), found.line), (Some("src/a.ts"), Some(3)));
    assert!(found.message.ends_with("TS2322: --noEmit --pretty false"), "{found:?}");

    std::fs::write(project.join("quiet"), "").unwrap();
    let limit = TierLimit::new(Duration::from_secs(60));
    let unsure = compile_touched(root.path(), &[touched("src/a.ts")], &limit, None);
    assert_eq!(unsure, TierCheckResult::Skipped, "that says nothing about the code");
}

#[test]
fn json_that_a_command_left_broken_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    // The search ends after half a second, so on a busy machine it may take more than one.
    let found = |at_least: usize| {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let found = broken_json_since(dir.path(), an_hour_ago);
            if found.len() >= at_least || Instant::now() >= end {
                return found;
            }
        }
    };
    write("fine.json", "{\n\"a\": 1, // with a comment\n}");
    write(".gitignore", "ignored.json\n");
    for name in ["ignored.json", "node_modules/a/package.json", "notes.txt", "old.json"] {
        write(name, "{");
    }
    write("large.json", &"[".repeat(4 * 1024 * 1024 + 1));
    let old = std::fs::File::options().write(true).open(dir.path().join("old.json")).unwrap();
    old.set_modified(an_hour_ago - Duration::from_secs(60)).unwrap();
    write("data/broken.JSON", "\u{feff}{\n\"a\" 1}");
    let first = found(1);
    let [broken] = &first[..] else { panic!("{first:?}") };
    assert_eq!((broken.path.as_deref(), broken.line), (Some("data/broken.JSON"), Some(2)));
    for index in 0..9 {
        write(&format!("data/{index}.json"), "[");
    }
    assert_eq!(found(5).len(), 5);
}
