//! h.apply_patch 契约测试：Add / 多 hunk Update / CRLF / 失败整体不写 / Delete / Move。

use std::fs;
use std::path::PathBuf;

use harness_store::{Store, StoreConfig};
use harness_tools::ToolGateway;
use harness_types::HarnessFeatures;
use serde_json::{json, Value};
use tempfile::TempDir;

struct Fx {
    _tmp: TempDir,
    ws: PathBuf,
    gw: ToolGateway,
}

fn fx() -> Fx {
    let tmp = TempDir::new().unwrap();
    let store_root = tmp.path().join("store");
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&store_root).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let store = Store::open(StoreConfig::new(&store_root)).unwrap();
    let gw = ToolGateway::new(&ws, store, HarnessFeatures::default());
    Fx { _tmp: tmp, ws, gw }
}

fn run(f: &mut Fx, patch: &str) -> Result<Value, harness_tools::ToolsError> {
    f.gw.call_tool("h.apply_patch", json!({ "patch": patch }))
}

#[test]
fn patch_lease_precedes_planning_and_move_preserves_utf16() {
    let mut f = fx();
    let keeper = f.gw.fork_for_keeper(Default::default());
    let lease = keeper.try_acquire_write_lease().unwrap();
    let patch = "*** Begin Patch\n*** Update File: x\n*** Move to: y\n@@\n-a\n+b\n*** End Patch";
    let err = f.gw.apply_patch(patch).unwrap_err();
    assert!(err.to_string().contains("workspace write lease"), "{err}");
    drop(lease);
    fs::write(f.ws.join("x"), b"\xfe\xff\0a\0\n").unwrap();
    f.gw.apply_patch(patch).unwrap();
    assert_eq!(fs::read(f.ws.join("y")).unwrap(), b"\xfe\xff\0b\0\n");
}

#[test]
fn write_insertion_keeps_existing_mixed_endings() {
    let mut f = fx();
    let path = f.ws.join("x");
    fs::write(&path, "a\r\nb\nc\r\n").unwrap();
    f.gw.call_tool("h.write", json!({"path":"x","content":"a\nx\nb\nc\n","force":true})).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), "a\r\nx\r\nb\nc\r\n");
}

#[test]
fn located_first_match_bom_and_mixed_endings() {
    let mut f = fx();
    let path = f.ws.join("x");
    fs::write(&path, "\u{feff}  head\r\n  old\n  old\r\n").unwrap();
    run(&mut f, "*** Begin Patch\n*** Update File: x\n@@ head\n-old\n+new\n*** End Patch").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "\u{feff}  head\r\nnew\n  old\r\n");
    run(&mut f, "*** Begin Patch\n*** Update File: x\n@@\n-  head\n+title\n*** End Patch").unwrap();
    assert!(fs::read_to_string(path).unwrap().starts_with("\u{feff}title\r\n"));
}

#[test]
fn move_preserves_source_encoding_and_preflights_whole_patch() {
    let mut f = fx();
    let gbk = b"\xd6\xd0\xce\xc4\r\n";
    fs::write(f.ws.join("x"), gbk).unwrap();
    assert!(run(&mut f, "*** Begin Patch\n*** Add File: first\n+ok\n*** Update File: x\n*** Move to: y\n@@\n-中文\n+😀\n*** End Patch").is_err());
    assert!(!f.ws.join("first").exists());
    assert_eq!(fs::read(f.ws.join("x")).unwrap(), gbk.as_ref());
    run(&mut f, "*** Begin Patch\n*** Update File: x\n*** Move to: y\n@@\n-中文\n+文件\n*** End Patch").unwrap();
    assert_eq!(fs::read(f.ws.join("y")).unwrap(), b"\xce\xc4\xbc\xfe\r\n");
}

#[test]
fn whole_replacement_can_switch_to_utf8_but_requires_revision_or_force() {
    let f = &mut fx();
    for raw in [vec![0xff, 0xfe, 0x01], b"\xd6\xd0\xce\xc4".to_vec()] {
        fs::write(f.ws.join("x"), &raw).unwrap();
        assert!(f.gw.call_tool("h.write", json!({"path":"x","content":"😀"})).is_err());
        assert_eq!(fs::read(f.ws.join("x")).unwrap(), raw);
        f.gw.call_tool("h.write", json!({"path":"x","content":"😀","force":true})).unwrap();
        assert_eq!(fs::read_to_string(f.ws.join("x")).unwrap(), "😀");
    }
}

#[test]
fn patch_reports_completed_writes_if_next_parent_is_a_file() {
    let mut f = fx();
    let err = run(&mut f, "*** Begin Patch\n*** Add File: first\n+x\n*** Add File: first/nested\n+y\n*** End Patch").unwrap_err();
    assert_eq!(fs::read_to_string(f.ws.join("first")).unwrap(), "x\n");
    assert!(err.to_string().contains("already written: first"), "{err}");
    assert_eq!(err.rejection_detail().unwrap()["written"], json!(["first"]));
}

#[test]
fn add_file_creates_content_and_rejects_existing() {
    let mut f = fx();
    let out = run(&mut f, "*** Begin Patch\n*** Add File: sub/new.ts\n+line1\n+line2\n*** End Patch").unwrap();
    assert_eq!(fs::read_to_string(f.ws.join("sub/new.ts")).unwrap(), "line1\nline2\n");
    assert_eq!(out[0]["path"], "sub/new.ts");
    assert_eq!(out[0]["operation"], "create");
    assert!(out[0]["after_rev_short"].as_str().unwrap().len() == 8);
    assert!(out[0]["unified_diff"].as_str().unwrap().contains("+line1"));
    assert!(run(&mut f, "*** Begin Patch\n*** Add File: sub/new.ts\n+x\n*** End Patch").is_err());
    assert_eq!(fs::read_to_string(f.ws.join("sub/new.ts")).unwrap(), "line1\nline2\n");
}

#[test]
fn update_with_multiple_hunks_and_context() {
    let mut f = fx();
    fs::write(f.ws.join("a.ts"), "one\ntwo\nthree\nfour\nfive\nsix\n").unwrap();
    let out = run(
        &mut f,
        "*** Begin Patch\n*** Update File: a.ts\n@@\n one\n-two\n+TWO\n three\n@@ five\n-six\n+SIX\n+seven\n*** End Patch",
    )
    .unwrap();
    assert_eq!(fs::read_to_string(f.ws.join("a.ts")).unwrap(), "one\nTWO\nthree\nfour\nfive\nSIX\nseven\n");
    assert_eq!(out[0]["operation"], "replace");
}

#[test]
fn crlf_file_stays_crlf() {
    let mut f = fx();
    fs::write(f.ws.join("w.txt"), b"a\r\nb\r\nc\r\n").unwrap();
    run(&mut f, "*** Begin Patch\n*** Update File: w.txt\n a\n-b\n+B\n+B2\n c\n*** End Patch").unwrap();
    assert_eq!(fs::read(f.ws.join("w.txt")).unwrap(), b"a\r\nB\r\nB2\r\nc\r\n");
}

#[test]
fn missing_context_writes_nothing() {
    let mut f = fx();
    fs::write(f.ws.join("a.txt"), "x\ny\n").unwrap();
    fs::write(f.ws.join("b.txt"), "p\nq\n").unwrap();
    let err = run(
        &mut f,
        "*** Begin Patch\n*** Add File: c.txt\n+c\n*** Update File: a.txt\n-x\n+X\n*** Update File: b.txt\n-nope\n+q\n*** Delete File: a.txt\n*** End Patch",
    );
    assert!(err.is_err());
    assert_eq!(fs::read_to_string(f.ws.join("a.txt")).unwrap(), "x\ny\n");
    assert_eq!(fs::read_to_string(f.ws.join("b.txt")).unwrap(), "p\nq\n");
    assert!(!f.ws.join("c.txt").exists());
    // ambiguous context is also rejected
    fs::write(f.ws.join("d.txt"), "k\nk\n").unwrap();
    assert!(run(&mut f, "*** Begin Patch\n*** Update File: d.txt\n-k\n+z\n*** End Patch").is_err());
    assert_eq!(fs::read_to_string(f.ws.join("d.txt")).unwrap(), "k\nk\n");
}

#[test]
fn delete_removes_file() {
    let mut f = fx();
    fs::write(f.ws.join("old.ts"), "bye\n").unwrap();
    let out = run(&mut f, "*** Begin Patch\n*** Delete File: old.ts\n*** End Patch").unwrap();
    assert!(!f.ws.join("old.ts").exists());
    assert_eq!(out[0]["operation"], "delete");
    assert!(out[0]["unified_diff"].as_str().unwrap().contains("-bye"));
    assert!(run(&mut f, "*** Begin Patch\n*** Delete File: old.ts\n*** End Patch").is_err());
}

#[test]
fn move_renames_and_edits_keeping_crlf() {
    let mut f = fx();
    fs::write(f.ws.join("from.txt"), b"a\r\nb\r\n").unwrap();
    let out = run(
        &mut f,
        "*** Begin Patch\n*** Update File: from.txt\n*** Move to: dir/to.txt\n a\n-b\n+c\n*** End Patch",
    )
    .unwrap();
    assert!(!f.ws.join("from.txt").exists());
    assert_eq!(fs::read(f.ws.join("dir/to.txt")).unwrap(), b"a\r\nc\r\n");
    assert_eq!(out.as_array().unwrap().len(), 2);
}
