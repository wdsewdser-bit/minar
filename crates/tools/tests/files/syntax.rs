//! The syntax of one file: the tool of its language, and what counts as "cannot tell".

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harness_tools::{
    classify_node_output, classify_rustfmt_output, detect_rust_edition, run_command_until, safe_cli_path_arg,
    BatchOptions, CancelToken, ChangeOperation, CommandExecOutcome, PreflightStatus, SyntaxCheck,
    SyntaxPreflightChecker, SyntaxToolOutcome, SyntaxToolRunner, SystemSyntaxToolRunner, ToolGateway, TouchedFile,
    WriteOptions,
};
use harness_types::HarnessFeatures;

use super::support::{syntax_gate, TestFixture};

/// A machine without any syntax tool.
struct NoTools;

impl SyntaxToolRunner for NoTools {
    fn check_syntax(&self, _check: &SyntaxCheck) -> SyntaxToolOutcome {
        SyntaxToolOutcome::Unavailable
    }
}

/// What the tool of this machine says about a file of the workspace.
fn system_check(fx: &TestFixture, ext: &str, rel: &str) -> SyntaxToolOutcome {
    SystemSyntaxToolRunner.check_syntax(&SyntaxCheck {
        workspace_root: &fx.workspace_root,
        file: &fx.workspace_root.join(rel),
        ext,
        deadline: std::time::Instant::now() + Duration::from_secs(10),
        cancel: &CancelToken::new(),
    })
}

#[test]
fn preflight_tier1_skip_on_uncertainty_never_false_positives_and_supports_injectable_tool_runner() {
    struct MockToolRunner {
        fail_ext: &'static str,
    }
    impl SyntaxToolRunner for MockToolRunner {
        fn check_syntax(&self, check: &SyntaxCheck) -> SyntaxToolOutcome {
            if check.ext == self.fail_ext {
                SyntaxToolOutcome::Failed { line: Some(3), message: "mock native syntax error".to_owned() }
            } else if matches!(check.ext, "rs" | "js" | "ts") {
                SyntaxToolOutcome::Passed
            } else {
                SyntaxToolOutcome::Unavailable
            }
        }
    }

    let fx = TestFixture::new();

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
    fx.seed_file(
        "src/js_single.js",
        b"const s = 'hello (world';
",
    );
    fx.seed_file("src/raw_stmt.rs", br##"let s = r#"("#;"##);
    fx.seed_file("src/raw_fn.rs", br##"pub fn raw_fn() { let _s = r#"("#; }"##);
    fx.seed_file(
        "src/tpl.js",
        b"const tpl = `unclosed ( in template 1`;
",
    );
    fx.seed_file(
        "src/script.py",
        b"def bad_or_unknown(: pass
",
    );
    fx.seed_file(
        "src/app.ts",
        b"export const s: string = 'hello (world';
",
    );
    fx.seed_file("src/bad_line.rs", b"fn f() { let _s = \"abc\\\n\"; let _broken = [; }\n");

    let tf = |rel: &str| TouchedFile {
        path_display: rel.to_owned(),
        abs_path: fx.workspace_root.join(rel),
        operation: ChangeOperation::Replace,
    };

    // 1. The check without any tool: lifetimes, raw strings, template strings and unknown languages (.py, .ts)
    //    are all Skipped and may be folded;
    //    a certain error (a [ that is not closed in a fn) is reported with its line.
    let fallback_checker = SyntaxPreflightChecker::with_runner(Arc::new(NoTools));

    for rel in ["src/life_fixture.rs", "src/raw_stmt.rs", "src/raw_fn.rs", "src/tpl.js", "src/script.py", "src/app.ts"]
    {
        let out = syntax_gate(&fallback_checker, &fx.workspace_root, &[tf(rel)]);
        assert_ne!(
            out.tier1_status,
            PreflightStatus::Failed,
            "{rel} must never fail Tier 1 conservatively: {:?}",
            out.diagnostics
        );
        assert_eq!(out.tier1_status, PreflightStatus::Skipped, "{rel} should be skipped cleanly under fallback");
        assert!(out.allow_squash);
    }

    let js_single_fallback = syntax_gate(&fallback_checker, &fx.workspace_root, &[tf("src/js_single.js")]);
    assert_ne!(js_single_fallback.tier1_status, PreflightStatus::Failed);
    assert!(js_single_fallback.allow_squash);

    let fallback_bad = syntax_gate(&fallback_checker, &fx.workspace_root, &[tf("src/bad_line.rs")]);
    assert_eq!(fallback_bad.tier1_status, PreflightStatus::Failed);
    assert_eq!(fallback_bad.diagnostics[0].line, Some(2));

    // 2. The default checker uses node and rustfmt, and without them falls back without ever a false Failed:
    let default_checker = SyntaxPreflightChecker::default();
    for rel in ["src/life_fixture.rs", "src/js_single.js", "src/raw_fn.rs"] {
        let out = syntax_gate(&default_checker, &fx.workspace_root, &[tf(rel)]);
        assert_ne!(
            out.tier1_status,
            PreflightStatus::Failed,
            "default checker must not false-positive on {rel}: {:?}",
            out.diagnostics
        );
        assert!(out.allow_squash);
    }
    let no_tool_lang = syntax_gate(&fallback_checker, &fx.workspace_root, &[tf("src/script.py")]);
    assert_eq!(no_tool_lang.tier1_status, PreflightStatus::Skipped);
    assert!(no_tool_lang.allow_squash);

    // 3. A SyntaxToolRunner of the test: pass and error without a real tool.
    let mocked_ok = SyntaxPreflightChecker::with_runner(Arc::new(MockToolRunner { fail_ext: "never" }));
    let mock_ok_out = syntax_gate(&mocked_ok, &fx.workspace_root, &[tf("src/app.ts")]);
    assert_eq!(mock_ok_out.tier1_status, PreflightStatus::Passed);

    let mocked_fail = SyntaxPreflightChecker::with_runner(Arc::new(MockToolRunner { fail_ext: "js" }));
    let mock_fail_out = syntax_gate(&mocked_fail, &fx.workspace_root, &[tf("src/js_single.js")]);
    assert_eq!(mock_fail_out.tier1_status, PreflightStatus::Failed);
    assert!(!mock_fail_out.allow_squash);
    assert_eq!(mock_fail_out.diagnostics[0].line, Some(3));
}

#[test]
fn preflight_rustfmt_stdin_respects_cargo_edition_and_allows_missing_mod() {
    let fx = TestFixture::new();
    fx.seed_file("Cargo.toml", b"[package]\nname = \"demo_r2\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    fx.seed_file("src/lib.rs", b"pub mod missing_sub;\npub fn ok() { let _ = gen { yield 1; }; }\n");

    let file_path = fx.workspace_root.join("src/lib.rs");
    assert_eq!(detect_rust_edition(&fx.workspace_root, &file_path), "2024");
    assert_eq!(detect_rust_edition(&fx.workspace_root, &fx.workspace_root.join("unrelated/foo.rs")), "2024");

    // A missing component, an unresolved module and an unknown exit code are all Skipped; only a real syntax error
    // with --> is Failed.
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
        classify_rustfmt_output(false, "error: expected one of `;` or `as`, found keyword `fn`\n --> stdin:2:1\n"),
        SyntaxToolOutcome::Failed { line: Some(2), .. }
    ));

    // With a rustfmt that knows 2024 on this machine, a real run over stdin must not fail for missing_sub or for gen.
    let outcome = system_check(&fx, "rs", "src/lib.rs");
    assert!(
        matches!(outcome, SyntaxToolOutcome::Passed | SyntaxToolOutcome::Skipped | SyntaxToolOutcome::Unavailable),
        "rustfmt stdin on missing_sub + edition 2024 must never false-positive fail: {outcome:?}"
    );
}

#[test]
fn preflight_tool_runner_timeout_and_dash_prefixed_filename_handling() {
    let fx = TestFixture::new();
    fx.seed_file("-v.js", b"const ok = 1;\n");
    fx.seed_file("-bad.js", b"const broken = (\n");

    // 1. A file name that starts with '-' is passed as ./-v.js, so that node --check does not read it as an option.
    assert_eq!(safe_cli_path_arg(Path::new("-v.js")), PathBuf::from("./-v.js"));
    assert_eq!(classify_node_output(false, "Error: Cannot find module './foo.js'\n"), SyntaxToolOutcome::Skipped);
    assert!(matches!(
        classify_node_output(false, "SyntaxError: Unexpected end of input\n"),
        SyntaxToolOutcome::Failed { .. }
    ));

    let ok_outcome = system_check(&fx, "js", "-v.js");
    if ok_outcome != SyntaxToolOutcome::Unavailable {
        assert_eq!(
            ok_outcome,
            SyntaxToolOutcome::Passed,
            "'-v.js' valid JS must pass under node --check with '--' & './' protection"
        );
        let bad_outcome = system_check(&fx, "js", "-bad.js");
        assert!(
            matches!(bad_outcome, SyntaxToolOutcome::Failed { .. }),
            "'-bad.js' invalid JS must fail under node --check: {bad_outcome:?}"
        );
    }

    // 2. A check that runs out of time is killed and returns TimedOut (Tier 1: Skipped).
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
    let timeout_res =
        run_command_until(slow_cmd, None, std::time::Instant::now() + Duration::from_millis(80), &CancelToken::new());
    assert!(
        matches!(timeout_res, CommandExecOutcome::TimedOut),
        "slow external checker must return TimedOut instead of hanging: {timeout_res:?}"
    );
}

#[test]
fn round3_preflight_missing_mod_submodule_not_failed() {
    let fx = TestFixture::new();
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let checker = Arc::new(SyntaxPreflightChecker::default());
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write("src/lib.rs", "pub mod missing_sub;\npub fn ok() {}\n", WriteOptions::default())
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
    fx.seed_file("Cargo.toml", b"[package]\nname = \"r2024_gen\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    assert_eq!(detect_rust_edition(&fx.workspace_root, &fx.workspace_root.join("src/lib.rs")), "2024");

    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let checker = Arc::new(SyntaxPreflightChecker::default());
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write("src/lib.rs", "pub fn g() { let _ = gen { yield 1; }; }\n", WriteOptions::default())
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
        fn check_syntax(&self, _check: &SyntaxCheck) -> SyntaxToolOutcome {
            classify_rustfmt_output(false, "error: the 'rustfmt' binary is not installed for this toolchain")
        }
    }

    let fx = TestFixture::new();
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };

    // 1. A missing component -> Tier 1 is Skipped, the squash is allowed.
    let checker_missing = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(MissingComponentRunner)));
    let mut gw_missing =
        ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features.clone(), checker_missing);
    gw_missing.begin_batch(BatchOptions::default()).expect("begin batch missing component");
    gw_missing.write("src/comp.rs", "pub fn x() {}\n", WriteOptions::default()).expect("write comp.rs");
    let rep_missing = gw_missing.commit_batch().expect("commit missing component");
    assert_eq!(rep_missing.preflight.as_ref().expect("outcome").status, PreflightStatus::Skipped);
    assert!(rep_missing.squash_allowed);

    // 2. No tool at all (NoTools) -> no false Failed.
    let fx2 = TestFixture::new();
    let checker_unavail = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(NoTools)));
    let mut gw_unavail = ToolGateway::with_checker(&fx2.workspace_root, fx2.open_store(), features, checker_unavail);
    gw_unavail.begin_batch(BatchOptions::default()).expect("begin batch unavailable");
    gw_unavail.write("src/unavail.rs", "pub fn x() {}\n", WriteOptions::default()).expect("write unavail.rs");
    let rep_unavail = gw_unavail.commit_batch().expect("commit unavailable");

    assert_ne!(rep_unavail.preflight.as_ref().expect("outcome").status, PreflightStatus::Failed);
    assert!(rep_unavail.squash_allowed);
}

#[test]
fn round3_preflight_subprocess_timeout_killed_and_marked_skipped() {
    struct SlowSubprocessRunner;
    impl SyntaxToolRunner for SlowSubprocessRunner {
        fn check_syntax(&self, _check: &SyntaxCheck) -> SyntaxToolOutcome {
            #[cfg(windows)]
            let mut cmd = {
                let mut c = harness_process::command("ping");
                c.args(["-n", "21", "127.0.0.1"]);
                c
            };
            #[cfg(not(windows))]
            let mut cmd = {
                let mut c = harness_process::command("sleep");
                c.arg("20");
                c
            };
            let _ = &mut cmd;
            match run_command_until(
                cmd,
                None,
                std::time::Instant::now() + Duration::from_millis(60),
                &CancelToken::new(),
            ) {
                CommandExecOutcome::TimedOut => SyntaxToolOutcome::Skipped,
                CommandExecOutcome::Completed { status, stderr, .. } => {
                    classify_rustfmt_output(status.success(), &stderr)
                }
                CommandExecOutcome::NotFound | CommandExecOutcome::SpawnFailed => SyntaxToolOutcome::Unavailable,
            }
        }
    }

    let fx = TestFixture::new();
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let checker = Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(SlowSubprocessRunner)));
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write("src/slow.rs", "pub fn slow() {}\n", WriteOptions::default()).expect("write slow.rs");

    let start = std::time::Instant::now();
    let report = gw.commit_batch().expect("commit timed out preflight batch");
    assert!(start.elapsed() < Duration::from_secs(10), "timed out subprocess must be killed promptly");
    assert_eq!(report.preflight.expect("preflight").status, PreflightStatus::Skipped);
    assert!(report.squash_allowed);
    assert_eq!(report.rejection_code, None);
}

#[test]
fn round3_preflight_dash_prefixed_filename_not_treated_as_option() {
    assert_eq!(safe_cli_path_arg(Path::new("-v.js")), PathBuf::from("./-v.js"));
    assert_eq!(safe_cli_path_arg(Path::new("--config-path=foo.js")), PathBuf::from("./--config-path=foo.js"));

    let fx = TestFixture::new();
    let features = HarnessFeatures { enable_silent_preflight: true, ..Default::default() };
    let checker = Arc::new(SyntaxPreflightChecker::default());
    let mut gw = ToolGateway::with_checker(&fx.workspace_root, fx.open_store(), features, checker);
    gw.begin_batch(BatchOptions::default()).expect("begin batch");
    gw.write("-v.js", "const ok = 1;\n", WriteOptions::default()).expect("write -v.js");

    let report = gw.commit_batch().expect("commit -v.js");
    let preflight = report.preflight.expect("preflight outcome");
    assert_ne!(
        preflight.status,
        PreflightStatus::Failed,
        "valid '-v.js' must never be parsed as CLI flag or fail Tier 1: {preflight:?}"
    );
    assert!(report.squash_allowed);

    // With node on this machine, a correct '-v.js' is Passed and a wrong '-bad.js' is still Failed.
    let direct_ok = system_check(&fx, "js", "-v.js");
    if direct_ok != SyntaxToolOutcome::Unavailable {
        assert_eq!(direct_ok, SyntaxToolOutcome::Passed);
        fx.seed_file("-bad.js", b"const broken = (\n");
        let direct_bad = system_check(&fx, "js", "-bad.js");
        assert!(matches!(direct_bad, SyntaxToolOutcome::Failed { .. }));
    }
}

#[test]
fn unsupported_python_is_skipped_with_reason_not_tier2_success() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::with_checker(
        &fx.workspace_root,
        fx.open_store(),
        HarnessFeatures::ultra_saver(),
        Arc::new(SyntaxPreflightChecker::with_runner(Arc::new(NoTools))),
    );
    gw.begin_batch(BatchOptions::with_two_tier()).unwrap();
    gw.write("broken.py", "def f()\n    pass\n", WriteOptions::default()).unwrap();
    let report = gw.commit_batch().unwrap();
    let pf = report.preflight.unwrap();
    assert_eq!(pf.status, PreflightStatus::Skipped);
    assert_eq!(pf.tier1_status, PreflightStatus::Skipped);
    assert_eq!(pf.tier2_status, PreflightStatus::NotRun);
    assert!(pf.diagnostics.iter().any(|d| d.message.contains("PRECHECK_SKIPPED")));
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
        syntax_gate(
            &SyntaxPreflightChecker::default(),
            &fx.workspace_root,
            &[TouchedFile {
                path_display: rel.to_owned(),
                abs_path: fx.workspace_root.join(rel),
                operation: ChangeOperation::Replace,
            }],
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
    let check = |rel: &str, source: &str| {
        fx.seed_file(rel, source.as_bytes());
        system_check(&fx, "js", rel)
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
        assert!(matches!(got, SyntaxToolOutcome::Failed { .. }), "{source}: {got:?}");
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
        assert_eq!(check("a.js", source), SyntaxToolOutcome::Skipped, "{source}");
    }

    // The nearest package.json decides, and a declared type leaves the file to Node.
    fx.seed_file("package.json", br#"{"type":"module"}"#);
    fx.seed_file("lib/package.json", br#"{"name":"lib"}"#);
    for (rel, source) in [("a.js", broken), ("a.js", "return 1;\n"), ("lib/a.js", broken)] {
        let got = check(rel, source);
        assert!(matches!(got, SyntaxToolOutcome::Failed { .. }), "{rel}: {got:?}");
    }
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
            let file = TouchedFile {
                abs_path: fx.workspace_root.join(&rel),
                path_display: rel,
                operation: ChangeOperation::Replace,
            };
            syntax_gate(&SyntaxPreflightChecker::default(), &fx.workspace_root, &[file])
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
