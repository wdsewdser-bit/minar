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

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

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
