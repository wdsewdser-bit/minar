//! h.read: the text, its revision, a part of it, and files too large for one answer.

use harness_tools::{compute_blake3, ReadOptions, ToolGateway};
use harness_types::HarnessFeatures;
use serde_json::json;

use super::support::TestFixture;

#[test]
fn read_returns_blake3_digest_slice_and_outline() {
    let fx = TestFixture::new();
    let src =
        "pub struct Widget {\n    pub id: u64,\n}\n\npub fn make_widget(id: u64) -> Widget {\n    Widget { id }\n}\n";
    fx.seed_file("src/lib.rs", src.as_bytes());
    let (expected_full, expected_short) = compute_blake3(src.as_bytes());

    let mut gw = fx.gateway();

    let res =
        gw.read("src/lib.rs", ReadOptions { start: Some(5), end: Some(7), outline_only: false }).expect("read slice");
    assert_eq!(res.blake3, expected_full);
    assert_eq!(res.rev_short, expected_short);
    assert_eq!(res.rev_short.len(), 8);
    assert_eq!(res.start_line, 5);
    assert_eq!(res.end_line, 7);
    assert_eq!(res.total_lines, 7);
    assert_eq!(res.numbered_content, "5: pub fn make_widget(id: u64) -> Widget {\n6:     Widget { id }\n7: }");

    // Verify JSON call_tool dispatch.
    let json_res = gw
        .call_tool("h.read", json!({ "path": "src/lib.rs", "outline_only": true }))
        .expect("call_tool h.read outline");
    assert_eq!(json_res["rev_short"], expected_short);
    let outline = json_res["outline"].as_array().expect("outline array");
    assert_eq!(outline.len(), 2);
    assert_eq!(outline[0]["line"], 1);
    assert_eq!(outline[1]["line"], 5);
}

#[test]
fn a_large_file_is_read_with_both_ends_and_the_revision_of_all_of_it() {
    let fx = TestFixture::new();
    let text = format!("FIRST\n{}\nLAST", "文".repeat(80_000));
    fx.seed_file("large.txt", text.as_bytes());
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::balanced());
    let value = gw.call_tool("h.read", json!({"path": "large.txt"})).unwrap();
    let content = value["content"].as_str().unwrap();
    assert!(content.starts_with("FIRST") && content.ends_with("LAST"));
    assert!(content.chars().count() <= 32768 && !content.contains('�'));
    assert_eq!(value["output_truncated"], true);
    assert_eq!(value["blake3"], compute_blake3(text.as_bytes()).0);
    assert_eq!(value["total_lines"], 3);
}

/// Lines are counted the same way whatever the encoding, also those below the part that was asked for. That a file is no
/// UTF-8 shows only at the first line that is not ASCII; then it is read again from its start.
#[test]
fn a_part_of_a_file_comes_with_the_number_of_all_its_lines() {
    let fx = TestFixture::new();
    fx.seed_file("utf8.txt", "one\n中2\n中3\n中4".as_bytes());
    fx.seed_file("gbk.txt", b"one\n\xd6\xd02\n\xd6\xd03\n\xd6\xd04");
    fx.seed_file("gbk.md", b"# A\n```\n# \xd6\xd0\n```\n## B\n");
    let gw = fx.gateway();
    let outline = gw.read("gbk.md", ReadOptions { outline_only: true, ..Default::default() }).unwrap().outline;
    assert_eq!(outline.iter().map(|heading| heading.line).collect::<Vec<_>>(), [1, 5]);
    for path in ["utf8.txt", "gbk.txt"] {
        let read = |start, end| gw.read(path, ReadOptions { start, end, outline_only: false });
        for (start, end, text, last) in [
            (None, Some(1), "one", 1),
            (Some(2), Some(3), "中2\n中3", 3),
            (Some(4), None, "中4", 4),
            (Some(3), Some(9), "中3\n中4", 4),
        ] {
            let part = read(start, end).unwrap();
            let numbered = text.lines().zip(start.unwrap_or(1)..).map(|(line, number)| format!("{number}: {line}"));
            assert_eq!(part.numbered_content, numbered.collect::<Vec<_>>().join("\n"), "{path}");
            assert_eq!((part.content.trim_end(), part.end_line, part.total_lines), (text, last, 4), "{path}");
            assert_eq!(part.bytes, fx.read_disk(path).len() as u64);
        }
        for (start, end, reason) in [
            (Some(0), None, "start line must be >= 1".to_owned()),
            (Some(3), Some(2), "end line (2) must be >= start line (3)".to_owned()),
            (Some(5), None, format!("start line (5) is past EOF ({path} has 4 lines)")),
        ] {
            let error = read(start, end).unwrap_err().to_string();
            assert!(error.contains(&reason), "{path}: {error}");
        }
    }
}

/// An outline that lacks lines looks like a complete one, so there is none for a file with too much of it.
#[test]
fn an_outline_too_long_for_the_answer_is_left_out() {
    let fx = TestFixture::new();
    let long = format!("pub fn a() {{}}\npub fn b() {{ /* {} */ }}\npub fn c() {{}}\n", "b".repeat(1 << 20));
    fx.seed_file("long.rs", long.as_bytes());
    let read = fx.gateway().read("long.rs", ReadOptions { outline_only: true, ..Default::default() }).unwrap();
    assert_eq!((read.outline.len(), read.total_lines), (0, 3));
    assert!(
        read.numbered_content.starts_with("1: pub fn a() {}\n") && read.numbered_content.ends_with("3: pub fn c() {}")
    );
}
