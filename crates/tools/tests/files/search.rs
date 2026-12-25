//! h.grep and h.glob.

use std::time::Duration;

use harness_tools::files::grep_workspace;
use harness_tools::{compute_blake3, GlobOptions, GrepOptions, ReadOptions, ToolGateway, ToolsError};
use harness_types::HarnessFeatures;
use serde_json::json;

use super::support::TestFixture;

#[test]
fn large_log_slice_and_explicit_grep_keep_digest_and_report_skips() {
    let fx = TestFixture::new();
    let mut log = b"needle\r\n".to_vec();
    log.extend(b"x\n".repeat(1_100_000));
    fx.seed_file("large.log", &log);
    fx.seed_file("second.log", b"other\n");
    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let slice = gw.read("large.log", ReadOptions { start: Some(1), end: Some(1), ..Default::default() }).unwrap();
    assert_eq!(slice.content, "needle\r\n");
    assert_eq!(slice.total_lines, 1_100_001);
    assert_eq!(slice.blake3, compute_blake3(&log).0);
    let eof = gw.read("second.log", ReadOptions { start: Some(999), ..Default::default() }).unwrap_err();
    assert!(eof.to_string().contains("past EOF"));
    let recursive = gw.grep("needle", GrepOptions::default()).unwrap();
    assert!(recursive.matches.is_empty());
    assert_eq!(recursive.skipped[0].path, "large.log");
    let direct = gw
        .grep("needle", GrepOptions { path: Some("large.log".into()), context_lines: 1, ..Default::default() })
        .unwrap();
    assert_eq!(direct.returned_count, 1);
    assert_eq!(direct.matches[0].rev_short, slice.rev_short);
    assert_eq!(direct.matches[0].after[0].text, "x");
    assert!(direct.skipped.is_empty());
    let glob = harness_tools::files::glob_workspace(
        &fx.workspace_root,
        "*.log",
        GlobOptions { max_files: Some(1), ..Default::default() },
    )
    .unwrap();
    assert_eq!(serde_json::to_value(glob).unwrap(), json!({"files":["large.log"],"returned_count":1,"truncated":true}));
}

#[test]
fn grep_matches_regex_glob_and_skips_ignored_and_binary() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"pub fn alpha() {}\npub fn beta_item() {}\n// tail\n");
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

    // Verify max_matches truncation flag.
    let truncated_res =
        gw.grep(r"pub fn", GrepOptions { max_matches: Some(1), ..Default::default() }).expect("grep truncated");
    assert_eq!(truncated_res.returned_count, 1);
    assert!(truncated_res.truncated);
}

/// One minified file used to put its whole line, megabytes of it, into the model's context.
#[test]
fn a_direct_grep_cuts_overlong_lines_around_the_hit_and_scripts_still_get_them_whole() {
    let fx = TestFixture::new();
    let line = format!("{}needle{}", "中".repeat(300_000), "b".repeat(900_000));
    fx.seed_file("bundle.min.js", format!("short needle\n{line}\ntail\n").as_bytes());
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    let direct = gw.call_tool("grep", json!({ "pattern": "needle", "context_lines": 1 })).unwrap();
    assert_eq!(direct["returned_count"], 2);
    assert_eq!(direct["matches"][0]["text"], "short needle");
    let hit = direct["matches"][1]["text"].as_str().unwrap();
    assert!(hit.contains("中needleb") && hit.chars().count() < 2_100, "{}", hit.chars().count());
    // Both notes are exact: what is left plus what was cut is the line.
    let cut = |s: &str| s.trim_matches(|c| c == '[' || c == ']').split(' ').next().unwrap().parse::<usize>().unwrap();
    let (left, rest) = hit.split_once(']').unwrap();
    let (kept, right) = rest.rsplit_once('[').unwrap();
    assert!(left.ends_with("chars cut") && right.ends_with("chars cut]"));
    assert_eq!(cut(left) + kept.chars().count() + cut(right), line.chars().count());
    // The same line as context of the first hit has no position to centre on; it keeps its start.
    let context = direct["matches"][0]["after"][0]["text"].as_str().unwrap();
    assert!(context.starts_with("中中") && context.chars().count() < 2_100);

    let scripted = gw.call_tool("h.grep", json!({ "pattern": "needle" })).unwrap();
    assert_eq!(scripted["matches"][1]["text"].as_str().unwrap().len(), line.len());
}

#[test]
fn grep_regex_avoids_exponential_backtracking_and_supports_class_escapes_and_bounds() {
    let fx = TestFixture::new();
    let redos_text = format!("{}c\nuser_1234 item=99 \t value\n", "a".repeat(32));
    fx.seed_file("src/redos.txt", redos_text.as_bytes());

    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());

    for pat in ["(a+)+b", "((a+)+)+b", "(a|a)+b"] {
        let start = std::time::Instant::now();
        let res = gw.grep(pat, GrepOptions::default()).expect("Thompson NFA regex must run without OOM/error");
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(5), "pattern {pat} took too long: {elapsed:?}");
        assert_eq!(res.matches.len(), 0);
    }

    let bounds = gw.grep(r"[\d]{2,4}", GrepOptions::default()).expect("character class escapes and bounded repeat");
    assert_eq!(bounds.matches.len(), 1);
    assert_eq!(bounds.matches[0].line, 2);

    let lazy = gw
        .grep(r"item=[\d]+?[\s]+value", GrepOptions::default())
        .expect("character class whitespace and lazy quantifier");
    assert_eq!(lazy.matches.len(), 1);
    assert_eq!(lazy.matches[0].line, 2);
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
        .grep("ghit", GrepOptions { glob: Some("src/*.rs".to_owned()), ..GrepOptions::default() })
        .expect("src/*.rs grep");
    let paths: Vec<_> = single_star.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["src/a.rs"]);

    let q_mark = gw
        .grep("ghit", GrepOptions { glob: Some("src?a.rs".to_owned()), ..GrepOptions::default() })
        .expect("src?a.rs grep");
    assert!(q_mark.matches.is_empty(), "? must never match /");

    let no_slash = gw
        .grep("ghit", GrepOptions { glob: Some("test*.rs".to_owned()), ..GrepOptions::default() })
        .expect("test*.rs grep");
    let no_slash_paths: Vec<_> = no_slash.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(no_slash_paths, vec!["test_top.rs"]);

    let multi_brace = gw
        .grep("ghit", GrepOptions { glob: Some("src/{a,b}.{rs,ts}".to_owned()), ..GrepOptions::default() })
        .expect("multi brace grep");
    let mut brace_paths: Vec<_> = multi_brace.matches.iter().map(|m| m.path.as_str()).collect();
    brace_paths.sort();
    assert_eq!(brace_paths, vec!["src/a.rs", "src/b.ts"]);
}

#[test]
fn glob_patterns_may_start_with_dot_slash_or_the_workspace_path() {
    let fx = TestFixture::new();
    for rel in ["top.rs", "src/a.rs", "src/nested/b.rs", "tests/c.rs"] {
        fx.seed_file(rel, b"pub fn ghit() {}\n");
    }
    let gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let glob = |pat: &str| gw.glob(pat, GlobOptions::default()).map(|r| r.files);
    let root = fx.workspace_root.display().to_string();

    assert_eq!(glob("./src/**/*.rs").unwrap(), ["src/a.rs", "src/nested/b.rs"]);
    assert_eq!(glob(r".\src\*.rs").unwrap(), ["src/a.rs"]);
    assert_eq!(glob(&format!("{root}/src/*.rs")).unwrap(), ["src/a.rs"]);
    assert_eq!(glob(&format!("{{{root}/src,./tests}}/*.rs")).unwrap(), ["src/a.rs", "tests/c.rs"]);
    #[cfg(windows)]
    assert_eq!(glob(&format!(r"{}\src\*.rs", root.to_ascii_uppercase())).unwrap(), ["src/a.rs"]);

    // A bare name still matches in every directory; written from the root it means the root only.
    assert_eq!(glob("*.rs").unwrap().len(), 4);
    assert_eq!(glob("./*.rs").unwrap(), ["top.rs"]);
    assert_eq!(glob(&format!("{root}/*.rs")).unwrap(), ["top.rs"]);

    let hits = gw.grep("ghit", GrepOptions { glob: Some("./src/*.rs".to_owned()), ..GrepOptions::default() }).unwrap();
    assert_eq!(hits.matches.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), ["src/a.rs"]);

    // Patterns that can never match say so instead of reporting no files.
    let outside = fx.workspace_root.with_file_name("elsewhere").display().to_string();
    for pat in [format!("{outside}/*.rs"), "../elsewhere/*.rs".to_owned(), "/src/*.rs".to_owned()] {
        let got = glob(&pat);
        assert!(matches!(got, Err(ToolsError::PathEscape { .. })), "{pat}: {got:?}");
    }
}

#[test]
fn a_line_after_a_hit_is_context_and_not_a_hit_one_line_off() {
    let d = tempfile::tempdir().unwrap();
    let content = (1..=600)
        .map(|n| {
            if n == 480 {
                "pub fn settle_timeout_window(ms:u64)->u64 {ms}\n".into()
            } else {
                format!("pub fn helper_{n}(x:u64)->u64 {{x}}\n")
            }
        })
        .collect::<String>();
    std::fs::write(d.path().join("scheduler.rs"), content).unwrap();
    let options = GrepOptions { context_lines: 1, ..Default::default() };
    let found = grep_workspace(d.path(), "settle_timeout_window", options).unwrap();
    assert_eq!(found.matches.len(), 1);
    assert_eq!(found.matches[0].line, 480);
    assert!(found.matches[0].text.contains("settle_timeout_window"));
    assert_eq!(found.matches[0].after[0].line, 481);
    assert!(found.matches[0].after[0].text.contains("helper_481"));
    let json = serde_json::to_value(found).unwrap();
    assert_eq!(json["matches"][0]["line"], 480);
    assert_eq!(json["matches"][0]["after"][0]["line"], 481);
}
