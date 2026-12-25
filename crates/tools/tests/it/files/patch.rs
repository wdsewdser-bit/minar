//! h.apply_patch: add, update with several hunks, CRLF, nothing written on a failure, delete, move.

use std::fs;
use std::path::PathBuf;

use harness_store::{Store, StoreConfig};
use harness_tools::ToolGateway;
use harness_types::HarnessFeatures;
use serde_json::{json, Value};
use tempfile::TempDir;

struct Fx {
    ws: PathBuf,
    gw: ToolGateway,
    /// Last, so that the database is closed before the directory is deleted.
    _tmp: TempDir,
}

fn fx() -> Fx {
    let tmp = TempDir::new().unwrap();
    let store_root = tmp.path().join("store");
    let ws = tmp.path().join("workspace");
    fs::create_dir_all(&store_root).unwrap();
    fs::create_dir_all(&ws).unwrap();
    let store = Store::open(StoreConfig::new(&store_root)).unwrap();
    let gw = ToolGateway::new(&ws, store, HarnessFeatures::default());
    Fx { ws, gw, _tmp: tmp }
}

fn run(f: &mut Fx, patch: &str) -> Result<Value, harness_tools::ToolsError> {
    f.gw.call_tool("h.apply_patch", json!({ "patch": patch }))
}

#[test]
fn patch_lease_precedes_planning_and_move_preserves_utf16() {
    let mut f = fx();
    let keeper = f.gw.fork_for_keeper(Default::default());
    let lock = keeper.write_lock();
    let lease = lock.lock().unwrap();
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
    assert!(run(
        &mut f,
        "*** Begin Patch\n*** Add File: first\n+ok\n*** Update File: x\n*** Move to: y\n@@\n-中文\n+😀\n*** End Patch"
    )
    .is_err());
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
    let err = run(&mut f, "*** Begin Patch\n*** Add File: first\n+x\n*** Add File: first/nested\n+y\n*** End Patch")
        .unwrap_err();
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
fn blank_lines_between_sections_are_no_part_of_a_hunk() {
    let mut f = fx();
    fs::write(f.ws.join("a.txt"), "a\nb\n\nc\n").unwrap();
    fs::write(f.ws.join("b.txt"), "x\ny\n").unwrap();
    let first = "*** Update File: a.txt\n\n@@\n a\n-b\n+B\n\n-c\n+C\n\n";
    let second = "*** Update File: b.txt\n@@\n-x\n+X\n\n@@\n-y\n+Y\n\n";
    run(&mut f, &format!("*** Begin Patch\n{first}{second}*** End Patch")).unwrap();
    // The one inside the hunk stands for a blank line of the file.
    assert_eq!(fs::read_to_string(f.ws.join("a.txt")).unwrap(), "a\nB\n\nC\n");
    assert_eq!(fs::read_to_string(f.ws.join("b.txt")).unwrap(), "X\nY\n");
}

#[test]
fn the_note_of_git_about_a_missing_last_newline_is_accepted() {
    let mut f = fx();
    fs::write(f.ws.join("a.txt"), "a\nb").unwrap();
    let note = "\\ No newline at end of file\n";
    let update = format!("*** Update File: a.txt\n@@ -1,2 +1,2 @@\n a\n-b\n{note}+c\n{note}");
    run(&mut f, &format!("*** Begin Patch\n{update}*** Add File: new.txt\n+one\n+two\n{note}*** End Patch")).unwrap();
    assert_eq!(fs::read_to_string(f.ws.join("a.txt")).unwrap(), "a\nc");
    assert_eq!(fs::read_to_string(f.ws.join("new.txt")).unwrap(), "one\ntwo");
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
    let out =
        run(&mut f, "*** Begin Patch\n*** Update File: from.txt\n*** Move to: dir/to.txt\n a\n-b\n+c\n*** End Patch")
            .unwrap();
    assert!(!f.ws.join("from.txt").exists());
    assert_eq!(fs::read(f.ws.join("dir/to.txt")).unwrap(), b"a\r\nc\r\n");
    assert_eq!(out.as_array().unwrap().len(), 2);
}

#[test]
fn a_move_can_change_only_the_case_of_the_name() {
    let mut f = fx();
    fs::write(f.ws.join("readme.md"), "a\nb\n").unwrap();
    let patch = "*** Begin Patch\n*** Update File: readme.md\n*** Move to: README.md\n a\n-b\n+c\n*** End Patch";
    run(&mut f, patch).unwrap();
    let names: Vec<_> = fs::read_dir(&f.ws).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["README.md"]);
    assert_eq!(fs::read_to_string(f.ws.join("README.md")).unwrap(), "a\nc\n");
    let same = patch.replace("readme.md", "README.md").replace("+c", "+d").replace("-b", "-c");
    assert!(run(&mut f, &same).unwrap_err().to_string().contains("duplicate path"));
}

#[cfg(unix)]
#[test]
fn a_moved_script_stays_executable() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut f = fx();
    fs::write(f.ws.join("a.sh"), "a\nb\n").unwrap();
    fs::set_permissions(f.ws.join("a.sh"), fs::Permissions::from_mode(0o750)).unwrap();
    run(&mut f, "*** Begin Patch\n*** Update File: a.sh\n*** Move to: bin/b.sh\n a\n-b\n+c\n*** End Patch").unwrap();
    assert_eq!(fs::metadata(f.ws.join("bin/b.sh")).unwrap().permissions().mode() & 0o777, 0o750);
}

#[test]
fn unified_diff_headers_and_out_of_order_hunks_succeed() {
    let mut f = fx();
    fs::write(
        f.ws.join("scene.js"),
        "function init() {\n  const a = 1;\n  return a;\n}\nfunction draw() {\n  const b = 2;\n  return b;\n}\n",
    )
    .unwrap();
    let patch = "*** Begin Patch\n*** Update File: scene.js\n@@ -5,3 +5,3 @@ function draw()\n   const b = 2;\n-  return b;\n+  return b * 2;\n@@ -1,3 +1,3 @@\n   const a = 1;\n-  return a;\n+  return a + 1;\n*** End Patch";
    run(&mut f, patch).unwrap();
    let content = fs::read_to_string(f.ws.join("scene.js")).unwrap();
    assert!(content.contains("return a + 1;"), "{content}");
    assert!(content.contains("return b * 2;"), "{content}");
}

#[test]
fn a_patch_with_bad_files_writes_nothing_and_names_the_reason_of_each() {
    let mut f = fx();
    for (name, text) in
        [("ok.js", "const x = 1;\n"), ("bad1.js", "const p = 1;\nconst q = 2;\n"), ("bad2.js", "const m = 1;\n")]
    {
        fs::write(f.ws.join(name), text).unwrap();
    }
    let ok = "*** Update File: ok.js\n-const x = 1;\n+const x = 9;\n";
    let bad1 = "*** Update File: bad1.js\n const p = 1;\n-const WRONG1 = 2;\n+const q = 3;\n";
    let bad2 = "*** Update File: bad2.js\n-const WRONG2 = 2;\n+const n = 3;\n";
    let reason1 = "apply_patch: hunk 1 of bad1.js: context not found (first line \"const p = 1;\"); closest match";
    let reason2 = "apply_patch: hunk 1 of bad2.js: context not found (first line \"const WRONG2 = 2;\")";
    let rest = "\n(1 other file(s) validated cleanly: ok.js; pass { partial: true } to commit valid files";
    for (sections, failed, texts) in [
        ([ok, bad1, ""], vec!["bad1.js"], vec![reason1, rest]),
        (
            [ok, bad1, bad2],
            vec!["bad1.js", "bad2.js"],
            vec!["2 file(s) failed validation (nothing written):\n[1] ", reason1, "\n[2] ", reason2, rest],
        ),
    ] {
        let err = run(&mut f, &format!("*** Begin Patch\n{}*** End Patch", sections.concat())).unwrap_err();
        assert_eq!(fs::read_to_string(f.ws.join("ok.js")).unwrap(), "const x = 1;\n");
        let (msg, detail) = (err.to_string(), err.rejection_detail().unwrap());
        let places: Vec<_> =
            texts.iter().map(|text| msg.find(text).unwrap_or_else(|| panic!("no {text:?} in {msg}"))).collect();
        assert!(places.is_sorted(), "{msg}");
        assert_eq!(detail["valid_files"], json!(["ok.js"]));
        let names: Vec<_> = detail["failed"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert_eq!(names, failed);
    }
}

#[test]
fn partial_mode_commits_valid_files_and_reports_failed_files() {
    let mut f = fx();
    fs::write(f.ws.join("good.js"), "const a = 1;\n").unwrap();
    fs::write(f.ws.join("bad.js"), "const x = 1;\nconst y = 2;\n").unwrap();
    let patch = "*** Begin Patch\n*** Add File: created.js\n+export const z = 3;\n*** Update File: good.js\n-const a = 1;\n+const a = 42;\n*** Update File: bad.js\n const x = 1;\n-const missing = 2;\n+const y = 99;\n*** End Patch";
    let err = f.gw.call_tool("h.apply_patch", json!({ "patch": patch, "partial": true })).unwrap_err();
    // Valid files are committed to disk while failed file remains untouched
    assert_eq!(fs::read_to_string(f.ws.join("created.js")).unwrap(), "export const z = 3;\n");
    assert_eq!(fs::read_to_string(f.ws.join("good.js")).unwrap(), "const a = 42;\n");
    assert_eq!(fs::read_to_string(f.ws.join("bad.js")).unwrap(), "const x = 1;\nconst y = 2;\n");
    let detail = err.rejection_detail().unwrap();
    assert_eq!(detail["partial"], json!(true));
    assert_eq!(detail["applied"].as_array().unwrap().len(), 2);
    assert_eq!(detail["failed"].as_array().unwrap().len(), 1);
    assert_eq!(detail["failed"][0]["path"], json!("bad.js"));
    // A file whose write fails is reported like one that does not fit, and the others are still written.
    let patch = "*** Begin Patch\n*** Add File: one\n+1\n*** Add File: one/below\n+2\n*** Update File: bad.js\n-gone\n+x\n*** Add File: two\n+3\n*** End Patch";
    let err = f.gw.call_tool("h.apply_patch", json!({ "patch": patch, "partial": true })).unwrap_err();
    let detail = err.rejection_detail().unwrap();
    let failed = |i: usize, key: &str| detail["failed"][i][key].as_str().unwrap();
    assert_eq!((failed(0, "path"), failed(1, "path")), ("bad.js", "one/below"));
    let msg = format!(
        "apply_patch(partial): committed 2 file(s): one, two; 2 file(s) failed:\n[1] {}\n[2] {}",
        failed(0, "error"),
        failed(1, "error")
    );
    assert!(err.to_string().ends_with(&msg), "{err}");
    assert_eq!(fs::read_to_string(f.ws.join("two")).unwrap(), "3\n");
    // When all files succeed in partial mode, returns normal array
    let ok = f
        .gw
        .call_tool(
            "h.apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Update File: bad.js\n const x = 1;\n-const y = 2;\n+const y = 99;\n*** End Patch",
                "partial": true
            }),
        )
        .unwrap();
    assert_eq!(ok.as_array().unwrap().len(), 1);
    assert_eq!(fs::read_to_string(f.ws.join("bad.js")).unwrap(), "const x = 1;\nconst y = 99;\n");
}
