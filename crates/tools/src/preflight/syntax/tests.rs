//! What the tools of the languages say about a file, and that a file nobody can judge is never called broken.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    classify_node_output, classify_rustfmt_output, detect_rust_edition, safe_cli_path_arg, SyntaxCheck,
    SyntaxToolOutcome, SyntaxToolRunner, SystemSyntaxToolRunner,
};
use crate::jobs::CancelToken;
use crate::journal::ChangeOperation;
use crate::preflight::{run_preflight_gate, PreflightOutcome, PreflightStatus, SyntaxPreflightChecker, TouchedFile};

/// Long enough for a busy machine that starts Python for the first time.
const LIMIT: Duration = Duration::from_secs(60);

/// The files of one test.
struct Files(tempfile::TempDir);

impl Files {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.0.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The first tier with the tools of this machine.
    fn check(&self, path: &str) -> PreflightOutcome {
        self.check_with(SyntaxPreflightChecker::default(), path)
    }

    /// The first tier with a tool of the test.
    fn check_by(&self, runner: impl SyntaxToolRunner, path: &str) -> PreflightOutcome {
        self.check_with(SyntaxPreflightChecker::with_runner(Arc::new(runner)), path)
    }

    fn check_with(&self, checker: SyntaxPreflightChecker, path: &str) -> PreflightOutcome {
        let file = TouchedFile {
            path_display: path.to_owned(),
            abs_path: self.0.path().join(path),
            operation: ChangeOperation::Replace,
        };
        run_preflight_gate(&(Arc::new(checker) as _), self.0.path(), &[file], LIMIT, true, LIMIT)
    }

    /// What the tool of this machine says.
    fn ask_tool(&self, path: &str) -> SyntaxToolOutcome {
        let file = self.0.path().join(path);
        SystemSyntaxToolRunner.check_syntax(&SyntaxCheck {
            workspace_root: self.0.path(),
            file: &file,
            ext: file.extension().unwrap().to_str().unwrap(),
            deadline: Instant::now() + LIMIT,
            cancel: &CancelToken::new(),
        })
    }
}

/// A tool with one answer.
struct Answer(SyntaxToolOutcome);

impl SyntaxToolRunner for Answer {
    fn check_syntax(&self, _: &SyntaxCheck) -> SyntaxToolOutcome {
        self.0.clone()
    }
}

/// Correct, but with brackets, quotes or modules that a simple reader stumbles over.
const CORRECT: [(&str, &str); 11] = [
    (
        "lifetime.rs",
        "pub struct Holder<'x>(&'x str);\nimpl<'x> Holder<'x> {\n    pub fn get<'a>(&'a self) -> &'a str { \"ok\" }\n}\n",
    ),
    ("raw_string.rs", r##"pub fn raw() { let _s = r#"("#; }"##),
    ("raw_bytes.rs", r##"pub fn raw() { let _s = br"("; }"##),
    ("quoted_bracket.rs", "pub fn open() -> char { '{' }\n"),
    ("comments.rs", "pub fn f() {} // ( isn't closed\n/* [ /* { */ ( */\npub fn g() -> &'static str { \"\\\"(\" }\n"),
    ("comments.js", "f(1); // ( isn't closed\n/* [ /* ( */\n"),
    ("string.js", "const a = 'it\\'s (', b = \"say \\\"[\";\n"),
    ("template.js", "const s = `unclosed ( in template 1`;\n"),
    ("regex.js", "const open = /[(\"]/.test('(');\n"),
    ("src/lib.rs", "pub mod missing_sub;\npub fn ok() {}\n"),
    ("src/gen.rs", "pub fn g() { let _ = gen { yield 1; }; }\n"),
];

#[test]
fn a_correct_file_is_never_called_broken() {
    let files = Files::new();
    files.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    for (path, text) in CORRECT {
        files.write(path, text);
        for found in [files.check(path), files.check_by(Answer(SyntaxToolOutcome::Unavailable), path)] {
            assert_ne!(found.tier1_status, PreflightStatus::Failed, "{path}: {found:?}");
            assert!(found.allow_squash);
        }
    }
}

#[test]
fn without_a_tool_only_a_certain_error_counts() {
    let files = Files::new();
    let check = |path: &str, text: &str| {
        files.write(path, text);
        files.check_by(Answer(SyntaxToolOutcome::Unavailable), path)
    };
    for (path, text) in [
        ("raw_statement.rs", r##"let s = r#"("#;"##),
        ("template.js", "const s = `unclosed ( in template 1`;\n"),
        ("broken.py", "def broken(: pass\n"),
        ("broken.ts", "export const s: string = (;\n"),
    ] {
        let found = check(path, text);
        assert_eq!(found.tier1_status, PreflightStatus::Skipped, "{path}: {found:?}");
        assert!(found.allow_squash);
    }

    for (path, text, line, message) in [
        (
            "continued.rs",
            "fn f() { let _s = \"abc\\\n\"; let _broken = [; }\n",
            2,
            "mismatched closing '}' (expected match for '[' from line 2)",
        ),
        ("closed.rs", "fn f() {}\n)\n", 2, "unmatched closing delimiter ')'"),
        ("open.js", "f(\n[\n(\n)\n", 2, "unclosed opening delimiter '['"),
        ("comment.rs", "fn f() {}\n/* /* */\n", 2, "unclosed block comment"),
        ("string.rs", "fn f() {\n\"(\\\"); }\n", 2, "unclosed string literal"),
        ("string.js", "let a = 'b\\\n';\nlet s = '(\\');\n", 3, "unclosed string literal"),
    ] {
        let broken = check(path, text);
        assert_eq!(broken.tier1_status, PreflightStatus::Failed, "{path}");
        assert!(!broken.allow_squash, "{path}");
        let found = &broken.diagnostics[0];
        assert_eq!((found.line, found.message.as_str()), (Some(line), message), "{path}");
    }
}

#[test]
fn the_answer_of_the_tool_is_the_result_of_the_file() {
    let files = Files::new();
    files.write("a.rs", "fn f() {}\n");
    let failed = SyntaxToolOutcome::Failed { line: Some(3), message: "broken".to_owned() };
    for (answer, status, line) in [
        (SyntaxToolOutcome::Passed, PreflightStatus::Passed, None),
        (SyntaxToolOutcome::Skipped, PreflightStatus::Skipped, None),
        (failed, PreflightStatus::Failed, Some(3)),
    ] {
        let found = files.check_by(Answer(answer), "a.rs");
        assert_eq!(found.tier1_status, status);
        assert_eq!(found.allow_squash, status != PreflightStatus::Failed);
        assert_eq!(found.diagnostics.iter().find_map(|found| found.line), line);
    }
}

#[test]
fn an_answer_that_names_no_syntax_error_decides_nothing() {
    for answer in [
        "error: toolchain 'stable-x86_64' does not have the component 'rustfmt' for target 'x86_64'; 'rustfmt' is not installed",
        "error: the 'rustfmt' binary is not installed for this toolchain",
        "error: couldn't read src\\missing_sub.rs: The system cannot find the file specified. (os error 2)",
    ] {
        assert_eq!(classify_rustfmt_output(false, answer), SyntaxToolOutcome::Skipped, "{answer}");
    }
    // The line with the error is part of the answer, whatever it says.
    let message = "error: expected one of `;` or `as`, found keyword `fn`".to_owned();
    let broken = format!("warning: unstable\n{message}\n --> stdin:2:1\n  |\n2 | \"rustfmt is not installed\"\n");
    assert_eq!(classify_rustfmt_output(false, &broken), SyntaxToolOutcome::Failed { line: Some(2), message });

    let missing = "Error: Cannot find module './foo.js'\n";
    assert_eq!(classify_node_output(false, missing), SyntaxToolOutcome::Skipped);
    let broken = "SyntaxError: Unexpected end of input\n";
    assert!(matches!(classify_node_output(false, broken), SyntaxToolOutcome::Failed { .. }));
}

#[test]
fn a_rust_file_has_the_edition_of_the_manifest_above_it() {
    let files = Files::new();
    files.write("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n");
    files.write("near/Cargo.toml", "[package]\nname = \"near\"\nversion = \"0.1.0\"\nedition = \"2018\"\n");
    for (path, edition) in [("src/lib.rs", "2024"), ("no/such/folder/foo.rs", "2024"), ("near/src/lib.rs", "2018")] {
        assert_eq!(detect_rust_edition(files.0.path(), &files.0.path().join(path)), edition, "{path}");
    }
}

#[test]
fn a_name_that_begins_with_a_dash_is_a_file_and_not_an_option() {
    assert_eq!(safe_cli_path_arg(Path::new("-v.js")), PathBuf::from("./-v.js"));
    assert_eq!(safe_cli_path_arg(Path::new("--config-path=foo.js")), PathBuf::from("./--config-path=foo.js"));

    let files = Files::new();
    files.write("-v.js", "const ok = 1;\n");
    files.write("-bad.js", "const broken = (\n");
    let answer = files.ask_tool("-v.js");
    if answer != SyntaxToolOutcome::Unavailable {
        assert_eq!(answer, SyntaxToolOutcome::Passed);
        let answer = files.ask_tool("-bad.js");
        assert!(matches!(answer, SyntaxToolOutcome::Failed { .. }), "{answer:?}");
    }
}

#[test]
fn only_a_config_file_may_have_comments_in_its_json() {
    let files = Files::new();
    files.write(
        "tsconfig.json",
        "{\n  // c\n  /* \"x\": , */\n  \"compilerOptions\": {\"strict\": true, \"p\": \"a//b,]\",},\n}\n",
    );
    files.write("bom.json", "\u{feff}{\"a\":1}");
    files.write("tsconfig.bad.json", "{\n  // c\n  \"a\":\n}\n");
    files.write("empty_comma.json", "{,}");

    let jsonc = files.check("tsconfig.json");
    assert_eq!(jsonc.tier1_status, PreflightStatus::Skipped, "{:?}", jsonc.diagnostics);
    assert!(jsonc.allow_squash);

    let bom = files.check("bom.json");
    assert_eq!(bom.tier1_status, PreflightStatus::Passed, "{:?}", bom.diagnostics);

    let bad = files.check("tsconfig.bad.json");
    assert_eq!(bad.tier1_status, PreflightStatus::Failed);
    assert_eq!(bad.diagnostics[0].line, Some(4));
    assert!(!bad.allow_squash);

    assert_eq!(files.check("empty_comma.json").tier1_status, PreflightStatus::Failed);

    for invalid in [
        r#"{"compilerOptions": {}} /* unfinished"#,
        r#"{"n": 1/* note */2}"#,
        r#"{"key": tru/* note */e}"#,
        r#"{"list":[1, /* c */ ,]}"#,
        r#"{"list":[ /* c */ ,]}"#,
        "{\"key\":1} // comment\rinvalid",
    ] {
        files.write("tsconfig.test.json", invalid);
        let result = files.check("tsconfig.test.json");
        assert_eq!(result.tier1_status, PreflightStatus::Failed, "{invalid}");
        assert!(!result.allow_squash, "{invalid}");
        assert!(!result.diagnostics.is_empty(), "{invalid}");
    }
    // Ordinary JSON consumers do not accept comments or dangling commas.
    files.write("package.json", r#"{"name":"demo",}"#);
    assert_eq!(files.check("package.json").tier1_status, PreflightStatus::Failed);
}

#[test]
fn js_without_a_package_type_is_parsed_not_passed_unread() {
    let files = Files::new();
    files.write("package.json", r#"{"name":"demo"}"#);
    let check = |path: &str, source: &str| {
        files.write(path, source);
        files.ask_tool(path)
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
    files.write("package.json", r#"{"type":"module"}"#);
    files.write("lib/package.json", r#"{"name":"lib"}"#);
    for (rel, source) in [("a.js", broken), ("a.js", "return 1;\n"), ("lib/a.js", broken)] {
        let got = check(rel, source);
        assert!(matches!(got, SyntaxToolOutcome::Failed { .. }), "{rel}: {got:?}");
    }
}

#[test]
fn python_and_typescript_are_parsed_and_not_run() {
    let files = Files::new();
    let python = harness_process::command(if cfg!(windows) { "python" } else { "python3" }).arg("--version").output();
    let judged = [PreflightStatus::Passed, PreflightStatus::Failed];
    for (path, expected, good, bad) in [
        (
            "a.py",
            if python.is_ok_and(|out| out.status.success()) { judged } else { [PreflightStatus::Skipped; 2] },
            "raise RuntimeError('not executed')\n",
            "def broken(:\n",
        ),
        ("a.ts", judged, "enum T { One, Two }; const x: T = T.One; throw new Error('not run');", "const x: number = ;"),
    ] {
        let found = [good, bad].map(|text| {
            files.write(path, text);
            files.check(path)
        });
        assert_eq!([found[0].status, found[1].status], expected, "{path}: {found:?}");
    }
}
