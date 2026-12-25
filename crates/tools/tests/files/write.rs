//! h.write and h.edit: what they change, and what they refuse because the file is not what the caller has seen.

use std::fs;
use std::time::Duration;

use harness_tools::files::atomic_write_bytes_cas;
use harness_tools::{
    compute_blake3, glob_workspace_with_cancel, grep_workspace_with_cancel, read_file_with_cancel, CancelToken,
    ChangeOperation, EditHunk, GlobOptions, GrepOptions, ReadOptions, ToolGateway, ToolsError, WriteOptions,
};
use harness_types::{BlobRef, HarnessFeatures, RejectionCode};
use serde_json::json;

use super::support::TestFixture;

#[test]
fn write_new_file_with_blank_expected_rev_creates_and_blank_on_existing_is_rejected() {
    let fx = TestFixture::new();
    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::balanced());
    let _ = gw.bootstrap_session().expect("bootstrap session");
    let created = gw
        .write("fresh.txt", "hello\n", WriteOptions { expected_rev: Some(String::new()), force: false })
        .expect("blank expected_rev creates new file");
    assert_eq!(created.operation, ChangeOperation::Create);
    assert_eq!(fx.read_disk("fresh.txt"), b"hello\n");
    let err = gw
        .write("fresh.txt", "bye\n", WriteOptions { expected_rev: Some("  ".into()), force: false })
        .expect_err("blank expected_rev must not blind-overwrite existing file");
    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("fresh.txt"), b"hello\n");
}

/// With a session the record of a change takes the bytes in, without one the journal does.
#[test]
fn both_sides_of_a_change_are_kept_in_the_store() {
    for with_session in [true, false] {
        let fx = TestFixture::new();
        fx.seed_file("a.txt", b"old\n");
        let store = fx.open_store();
        let mut gw = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::balanced());
        if with_session {
            gw.bootstrap_session().unwrap();
        }
        gw.write("a.txt", "new\n", WriteOptions { expected_rev: None, force: true }).unwrap();
        for content in [b"old\n", b"new\n"] {
            let hash = BlobRef::from_bytes(content, "text/plain").blake3;
            let kept = store.get_blob(&hash).unwrap();
            assert_eq!(kept.as_deref(), Some(content.as_slice()), "with a session: {with_session}");
        }
    }
}

#[test]
fn edit_and_write_persist_two_phase_blake3_snapshot_and_similar_diff() {
    let fx = TestFixture::new();
    let original = "fn value() -> i32 {\n    10\n}\n";
    fx.seed_file("src/lib.rs", original.as_bytes());

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store.clone(), HarnessFeatures::balanced());
    let (ws_id, sess_id) = gw.bootstrap_session().expect("bootstrap session");
    let _ = (ws_id, sess_id);

    let read_res = gw.read("src/lib.rs", ReadOptions::default()).expect("read");
    let edit_res = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk { start: 1, end: 3, old_anchor: "    10".to_owned(), new_text: "    42".to_owned() }],
            &read_res.rev_short,
        )
        .expect("edit with valid rev");

    assert_eq!(edit_res.operation, ChangeOperation::Replace);
    assert_eq!(edit_res.before_rev_short.as_deref(), Some(read_res.rev_short.as_str()));
    assert!(edit_res.unified_diff.contains("--- a/src/lib.rs"));
    assert!(edit_res.unified_diff.contains("+++ b/src/lib.rs"));
    assert!(edit_res.unified_diff.contains("-    10"));
    assert!(edit_res.unified_diff.contains("+    42"));

    // Verify pre-write snapshot was persisted in harness-store and matches original bytes verbatim.
    let before_hash = edit_res.before_blake3.as_deref().expect("before_blake3");
    let stored_before = fx.open_store().get_blob(before_hash).expect("load blob").expect("blob exists");
    assert_eq!(stored_before, original.as_bytes());
    assert_eq!(fx.read_disk("src/lib.rs"), b"fn value() -> i32 {\n    42\n}\n");

    // Verify file_change table recorded via harness-store.
    let cp_count: i64 = store
        .read_with(|conn| {
            let count = conn.query_row(
                "SELECT COUNT(*) FROM file_change WHERE path_display = 'src/lib.rs' AND phase = 'applied'",
                [],
                |r| r.get(0),
            )?;
            Ok(count)
        })
        .expect("query file_change");
    assert_eq!(cp_count, 1);

    // Verify h.write create & CAS replace.
    let created = gw.write("src/new_mod.rs", "pub fn hi() {}\n", WriteOptions::default()).expect("write new file");
    assert_eq!(created.operation, ChangeOperation::Create);
    assert!(created.before_rev_short.is_none());
    assert_eq!(fx.read_disk("src/new_mod.rs"), b"pub fn hi() {}\n");

    let replaced = gw
        .write(
            "src/new_mod.rs",
            "pub fn hi() -> i32 { 1 }\n",
            WriteOptions { expected_rev: Some(created.after_rev_short), force: false },
        )
        .expect("write replace with CAS rev");
    assert_eq!(replaced.operation, ChangeOperation::Replace);
    assert!(replaced.unified_diff.contains("+pub fn hi() -> i32 { 1 }"));
}

#[test]
fn stale_revision_rejects_edit_and_write_preserving_external_modification() {
    let fx = TestFixture::new();
    fx.seed_file("src/lib.rs", b"line1\nline2\nline3\n");

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());

    let r = gw.read("src/lib.rs", ReadOptions::default()).expect("initial read");

    // Simulate external process modifying the file on disk.
    let external_bytes = b"line1\nexternal_change\nline3\n";
    fx.seed_file("src/lib.rs", external_bytes);
    let (ext_full, ext_short) = compute_blake3(external_bytes);

    let err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk { start: 1, end: 3, old_anchor: "line2".to_owned(), new_text: "model_change".to_owned() }],
            &r.rev_short,
        )
        .expect_err("stale revision on edit must fail");

    assert_eq!(err.rejection_code(), Some(RejectionCode::StaleRevision));
    let detail = err.rejection_detail().expect("rejection detail");
    assert_eq!(detail["actual_rev_short"], ext_short);
    assert_eq!(detail["actual_blake3"], ext_full);
    assert!(detail["slice"]["numbered_lines"].as_str().unwrap().contains("2: external_change"));
    // External modification must remain untouched.
    assert_eq!(fx.read_disk("src/lib.rs"), external_bytes);

    // h.write with an old rev, or without a rev and force, is refused with STALE_REVISION and never overwrites.
    // h.write with stale expected_rev or missing expected_rev/force also rejects STALE_REVISION.
    let write_err_stale = gw
        .write(
            "src/lib.rs",
            "overwrite attempt",
            WriteOptions { expected_rev: Some(r.rev_short.clone()), force: false },
        )
        .expect_err("stale write must fail");
    assert_eq!(write_err_stale.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/lib.rs"), external_bytes);

    let write_err_blind = gw
        .write("src/lib.rs", "blind overwrite", WriteOptions::default())
        .expect_err("blind overwrite of existing file must fail");
    assert_eq!(write_err_blind.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/lib.rs"), external_bytes);
}

#[test]
fn anchor_mismatch_rejects_ambiguous_or_out_of_range_without_fuzzy_patch() {
    let fx = TestFixture::new();
    fx.seed_file(
        "src/lib.rs",
        b"fn a() {\n    return 1;\n}\nfn b() {\n    return 1;\n}\nfn c() {\n    unique_target();\n}\n",
    );

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::default());
    let rev = gw.read("src/lib.rs", ReadOptions::default()).unwrap().rev_short;

    // 1) "return 1;" occurs twice in the lines 1 to 6 -> ANCHOR_MISMATCH
    let amb_err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk { start: 1, end: 6, old_anchor: "return 1;".to_owned(), new_text: "return 2;".to_owned() }],
            &rev,
        )
        .expect_err("ambiguous anchor must fail");
    assert_eq!(amb_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    assert_eq!(amb_err.rejection_detail().unwrap()["match_count"], 2);

    // 2) not in the lines 7 to 9 but twice in the file -> no new place, ANCHOR_MISMATCH
    let miss_err = gw
        .edit(
            "src/lib.rs",
            vec![EditHunk { start: 7, end: 9, old_anchor: "return 1;".to_owned(), new_text: "return 3;".to_owned() }],
            &rev,
        )
        .expect_err("out-of-range anchor that is ambiguous file-wide must fail");
    assert_eq!(miss_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    assert_eq!(miss_err.rejection_detail().unwrap()["match_count"], 0);

    // 3) the target is line 8, the call says 1 to 3, the anchor is unique -> it is found exactly, not by similarity
    gw.edit(
        "src/lib.rs",
        vec![EditHunk { start: 1, end: 3, old_anchor: "unique_target();".to_owned(), new_text: "other();".to_owned() }],
        &rev,
    )
    .expect("out-of-range anchor unique in whole file is relocated");
    let after = fs::read_to_string(fx.workspace_root.join("src/lib.rs")).unwrap();
    assert!(after.contains("    other();\n") && !after.contains("unique_target"));
}

#[test]
fn shortened_file_rejection_slices_stay_clamped_and_valid() {
    let fx = TestFixture::new();
    fx.seed_file("src/shrink.rs", b"l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n");

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let r = gw.read("src/shrink.rs", ReadOptions::default()).expect("read original 10 lines");

    // Shorten file on disk to 2 lines.
    fx.seed_file("src/shrink.rs", b"only1\nonly2\n");

    let stale_err = gw
        .edit(
            "src/shrink.rs",
            vec![EditHunk { start: 8, end: 10, old_anchor: "l8".to_owned(), new_text: "x".to_owned() }],
            &r.rev_short,
        )
        .expect_err("stale revision must fail");
    assert_eq!(stale_err.rejection_code(), Some(RejectionCode::StaleRevision));
    let stale_detail = stale_err.rejection_detail().expect("stale detail");
    let st_start = stale_detail["slice"]["start_line"].as_u64().unwrap();
    let st_end = stale_detail["slice"]["end_line"].as_u64().unwrap();
    assert!(st_start <= st_end && !stale_detail["slice"]["numbered_lines"].as_str().unwrap().is_empty());

    let fresh = gw.read("src/shrink.rs", ReadOptions::default()).expect("read shortened file");
    let anchor_err = gw
        .edit(
            "src/shrink.rs",
            vec![EditHunk {
                start: 8,
                end: 10,
                // The file became shorter, the line number is past its end, and "only" occurs twice -> no new place.
                old_anchor: "only".to_owned(),
                new_text: "x".to_owned(),
            }],
            &fresh.rev_short,
        )
        .expect_err("out of range line on shortened file must fail");
    assert_eq!(anchor_err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    let anc_detail = anchor_err.rejection_detail().expect("anchor detail");
    let ctx_slice = anc_detail["context_slice"].as_str().unwrap();
    assert!(ctx_slice.contains("1: only1") && ctx_slice.contains("2: only2"));
}

#[test]
fn atomic_write_bytes_cas_blocks_pre_rename_external_write() {
    let fx = TestFixture::new();
    fx.seed_file("src/cas.txt", b"v1");
    let (v1_hash, _) = compute_blake3(b"v1");
    let abs = fx.workspace_root.join("src/cas.txt");

    // Simulate concurrent external write before rename.
    fx.seed_file("src/cas.txt", b"v2");
    let cas_err = atomic_write_bytes_cas(&abs, Some(&v1_hash), b"v3").expect_err("pre-rename CAS mismatch must reject");
    assert_eq!(cas_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/cas.txt"), b"v2");
}

#[test]
fn round3_force_write_pre_rename_cas_detects_external_create_and_overwrite() {
    let fx = TestFixture::new();

    // 1. A new file (no bytes before): somebody else creates it first with "user_data" -> the write is refused, nothing is
    // overwritten and no rollback deletes it.
    let new_abs = fx.workspace_root.join("src/new.rs");
    fx.seed_file("src/new.rs", b"user_data");
    let create_race_err = atomic_write_bytes_cas(&new_abs, None, b"agent_v1")
        .expect_err("force write CAS with before=None must reject externally created file");
    assert_eq!(create_race_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/new.rs"), b"user_data");

    // 2. An existing file that is changed after it was read -> STALE_REVISION, the foreign content stays.
    fx.seed_file("src/old.rs", b"v1");
    let (v1_hash, _) = compute_blake3(b"v1");
    fx.seed_file("src/old.rs", b"external_user_edit");
    let overwrite_race_err =
        atomic_write_bytes_cas(&fx.workspace_root.join("src/old.rs"), Some(&v1_hash), b"agent_force")
            .expect_err("force write CAS must reject externally modified file");
    assert_eq!(overwrite_race_err.rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fx.read_disk("src/old.rs"), b"external_user_edit");

    // 3. Without anybody else, force:true writes.
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    gw.write("src/clean_force.rs", "pub fn clean_force() {}\n", WriteOptions { expected_rev: None, force: true })
        .expect("clean force write succeeds");
    assert_eq!(fx.read_disk("src/clean_force.rs"), b"pub fn clean_force() {}\n");
}

#[cfg(windows)]
#[test]
fn a_file_that_another_program_holds_open_is_written_once_it_is_free_and_left_alone_until_then() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    let fx = TestFixture::new();
    fx.seed_file("held.txt", b"old");
    let path = fx.workspace_root.join("held.txt");
    let hold = || fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).unwrap();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let (_, session) = gw.bootstrap_session().unwrap();
    let force = || WriteOptions { force: true, ..WriteOptions::default() };
    let old = compute_blake3(b"old").1;
    let files = || fs::read_dir(&fx.workspace_root).unwrap().count();
    let files_before = files();

    let holder = hold();
    let edit = vec![EditHunk { start: 1, end: 1, old_anchor: "old".into(), new_text: "new".into() }];
    let refused = [
        gw.write("held.txt", "new", force()).unwrap_err(),
        gw.edit("held.txt", edit, &old).unwrap_err(),
        gw.apply_patch("*** Begin Patch\n*** Delete File: held.txt\n*** End Patch").unwrap_err(),
    ];
    for error in refused {
        assert!(matches!(error, ToolsError::Io(_)), "{error:?}");
        let text = error.to_string();
        assert!(
            text.contains("held.txt was not changed: ") && text.contains("another program may have it open"),
            "{text}"
        );
    }
    assert_eq!(fx.read_disk("held.txt"), b"old");
    assert_eq!(files(), files_before, "a temporary file is left");
    assert!(gw.journal().entries().is_empty());
    let events = gw.journal().store().list_events(session.as_str(), 0, 100).unwrap();
    assert!(!events.iter().any(|e| e.event_id.as_str().starts_with("ev-fc-uncertain-")));

    // On a machine under load the program can hold the file for longer than the write waits.
    drop(holder);
    let written = (0..20).any(|_| {
        let holder = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(holder);
        });
        let result = gw.write("held.txt", "new", force());
        release.join().unwrap();
        result.is_ok()
    });
    assert!(written);
    assert_eq!(fx.read_disk("held.txt"), b"new");
}

#[test]
fn sync_file_tools_return_cancelled_early_when_token_already_cancelled() {
    let fx = TestFixture::new();
    fx.seed_file(
        "src/a.rs",
        b"pub fn alpha() {}
",
    );
    fx.seed_file(
        "src/b.rs",
        b"pub fn beta() {}
",
    );

    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::default());
    let token = CancelToken::new();
    token.cancel();

    let grep_err = grep_workspace_with_cancel(&fx.workspace_root, "alpha", GrepOptions::default(), Some(&token))
        .expect_err("pre-cancelled grep must fail with Cancelled");
    assert!(matches!(grep_err, ToolsError::Cancelled(_)), "{grep_err:?}");

    let glob_err = glob_workspace_with_cancel(&fx.workspace_root, "**/*.rs", GlobOptions::default(), Some(&token))
        .expect_err("pre-cancelled glob must fail with Cancelled");
    assert!(matches!(glob_err, ToolsError::Cancelled(_)), "{glob_err:?}");

    let read_err = read_file_with_cancel(&fx.workspace_root, "src/a.rs", ReadOptions::default(), Some(&token))
        .expect_err("pre-cancelled read must fail with Cancelled");
    assert!(matches!(read_err, ToolsError::Cancelled(_)), "{read_err:?}");

    for (tool, args) in [
        ("h.grep", json!({ "pattern": "alpha" })),
        ("h.glob", json!({ "pattern": "**/*.rs" })),
        ("h.read", json!({ "path": "src/a.rs" })),
    ] {
        let err = gw
            .call_tool_with_cancel(tool, args, Some(token.clone()))
            .expect_err("gateway call with cancelled token must fail");
        assert!(matches!(err, ToolsError::Cancelled(_)), "{tool}: {err:?}");
    }
}

/// A clipped read still carries the file's real revision, so writing it back whole used to delete the middle.
#[test]
fn write_refuses_a_clipped_read_while_edits_and_full_reads_keep_working() {
    let fx = TestFixture::new();
    let text = (0..6000).map(|i| format!("line {i}\n")).collect::<String>();
    fx.seed_file("big.txt", text.as_bytes());
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::balanced());
    gw.bootstrap_session().unwrap();
    let clipped = gw.call_tool("h.read", json!({ "path": "big.txt" })).unwrap();
    assert_eq!(clipped["output_truncated"], true);
    let rev = clipped["rev_short"].as_str().unwrap();
    let body = clipped["content"].as_str().unwrap().replace("line 3\n", "changed 3\n");
    for args in [
        json!({ "path": "big.txt", "content": body, "expected_rev": rev }),
        json!({ "path": "big.txt", "content": body, "force": true }),
        json!({ "path": "big.txt", "content": body.replace('\n', "\r\n"), "expected_rev": rev }),
        json!({ "path": "copy.txt", "content": body }),
    ] {
        let err =
            gw.call_tool("h.write", args).map(|_| ()).expect_err("a clipped read must not replace a file").to_string();
        assert!(err.contains("h.edit") && err.contains("force: true"), "{err}");
    }
    assert_eq!(fx.read_disk("big.txt"), text.as_bytes());
    assert!(!fx.workspace_root.join("copy.txt").exists());

    // The same revision still anchors a local edit, and a complete read can be written back.
    gw.call_tool(
        "h.edit",
        json!({ "path": "big.txt", "expected_rev": rev,
        "edits": [{ "start": 4, "end": 4, "old_anchor": "line 3", "new_text": "changed 3" }] }),
    )
    .unwrap();
    let full = gw.call_tool("h.read", json!({ "path": "big.txt", "force": true })).unwrap();
    let body = full["content"].as_str().unwrap().replace("line 5999\n", "last\n");
    gw.call_tool("h.write", json!({ "path": "big.txt", "content": body, "expected_rev": full["rev_short"] })).unwrap();
    assert_eq!(
        fx.read_disk("big.txt"),
        text.replace("line 3\n", "changed 3\n").replace("line 5999\n", "last\n").as_bytes()
    );
}

/// Shell output uses a generic marker: fine in a log, not in place of a file read through the shell.
#[test]
fn clipped_shell_output_may_be_saved_as_a_log_but_not_over_a_file_by_revision() {
    let fx = TestFixture::new();
    fx.seed_file("src/app.rs", b"fn a() {}\nfn b() {}\nfn c() {}\n");
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::balanced());
    gw.bootstrap_session().unwrap();
    let clipped = format!("fn a() {{}}{}fn c() {{}}\n", harness_tools::output_limit::MARK);
    let rev = gw.read("src/app.rs", ReadOptions::default()).unwrap().rev_short;
    let err =
        gw.call_tool("h.write", json!({ "path": "src/app.rs", "content": clipped, "expected_rev": rev })).unwrap_err();
    assert!(err.to_string().contains("force: true"), "{err}");

    // New log, overwritten log, and a log that already holds the marker all stay possible.
    gw.call_tool("h.write", json!({ "path": "run.log", "content": clipped })).unwrap();
    let rev = gw.read("run.log", ReadOptions::default()).unwrap().rev_short;
    gw.call_tool("h.write", json!({ "path": "run.log", "content": format!("again\n{clipped}"), "expected_rev": rev }))
        .unwrap();
    fx.seed_file("old.log", b"short\n");
    gw.call_tool("h.write", json!({ "path": "old.log", "content": clipped, "force": true })).unwrap();
}
