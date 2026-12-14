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
