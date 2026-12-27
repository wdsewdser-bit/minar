use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Duration;

use harness_types::RejectionCode;
use serde_json::{json, Value};
use tempfile::TempDir;

use super::atomic::{atomic_write_bytes, atomic_write_bytes_cas};
use super::edit::{anchor_matches, prepare_edit, resolve_edit_args, EditHunk};
use super::read::{read_file_with_cancel, ReadOptions};
use super::write::build_unified_diff;
use super::{compute_blake3, on_file_step};
use crate::ToolsError;

#[test]
fn prepare_edit_eol_fallback_crlf_file_with_lf_anchor() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("crlf.txt");
    let initial = b"alpha\r\nbeta\r\ngamma\r\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);

    let prepared = prepare_edit(
        tmp.path(),
        "crlf.txt",
        vec![EditHunk {
            start: 1,
            end: 3,
            old_anchor: "alpha\nbeta".to_owned(),
            new_text: "alpha\nbeta_updated".to_owned(),
        }],
        &rev,
    )
    .expect("CRLF file with LF anchor should succeed via EOL fallback");

    assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "alpha\r\nbeta_updated\r\ngamma\r\n");
}

#[test]
fn an_old_text_that_is_not_in_the_file_gets_the_closest_lines() {
    let tmp = TempDir::new().expect("tempdir");
    let text = "def one(a):\n    return a\n\ndef two(left, right):\n    total = left + right\n    return total\n";
    fs::write(tmp.path().join("m.py"), text).unwrap();
    let error = |old: &str| {
        resolve_edit_args(tmp.path(), "m.py", json!([{"old": old, "new": "x"}]), None).unwrap_err().to_string()
    };
    let near = error("def two(left, right):\n    total = left - right");
    assert!(
        near.ends_with("are:\n3: \n4: def two(left, right):\n5:     total = left + right\n6:     return total"),
        "{near}"
    );
    assert!(error("something else entirely").ends_with("no lines of the file are close to it"));
}

#[test]
fn string_edit_contract_failure_overlap_and_mixed_eol() {
    let tmp = TempDir::new().expect("tempdir");
    // 1. One hunk of several fails: the whole edit fails and the file keeps its bytes.
    let initial: &[u8] = b"a = 1\nb = 2\nc = 3\n";
    fs::write(tmp.path().join("m.py"), initial).unwrap();
    let (_, rev) = compute_blake3(initial);
    let err =
        resolve_edit_args(tmp.path(), "m.py", json!([{"old": "a = 1", "new": "z"}, {"old": "nope", "new": "y"}]), None)
            .unwrap_err();
    assert!(err.to_string().contains("found 0"), "{err}");
    let bad_line = prepare_edit(
        tmp.path(),
        "m.py",
        vec![
            EditHunk { start: 1, end: 1, old_anchor: "a = 1".into(), new_text: "z".into() },
            EditHunk { start: 3, end: 3, old_anchor: "nope".into(), new_text: "y".into() },
        ],
        &rev,
    );
    assert!(bad_line.is_err());
    assert_eq!(fs::read(tmp.path().join("m.py")).unwrap(), initial);

    // 2. Two separate strings in one line can change together, in any order and side by side; only edits of the
    // same text overlap.
    fs::write(tmp.path().join("o.py"), b"x = 1; y = 2\n").unwrap();
    let edit = |edits: Value| {
        let (h, r) = resolve_edit_args(tmp.path(), "o.py", edits, None).unwrap();
        prepare_edit(tmp.path(), "o.py", h, &r).map(|p| String::from_utf8(p.after_bytes).unwrap())
    };
    let swapped = json!([{"old": "y = 2", "new": "y = 8"}, {"old": "x = 1", "new": "x = 9"}]);
    assert_eq!(edit(swapped).unwrap(), "x = 9; y = 8\n");
    let side_by_side = json!([{"old": "x = 1;", "new": "x = 9,"}, {"old": " y = 2", "new": ""}]);
    assert_eq!(edit(side_by_side).unwrap(), "x = 9,\n");
    for same in [
        json!([{"old": "x = 1; y", "new": "a"}, {"old": "y = 2", "new": "b"}]),
        json!([{"old": "x = 1", "new": "a"}, {"old": "x = 1", "new": "b"}]),
    ] {
        let err = edit(same).unwrap_err();
        assert!(err.to_string().contains("overlapping edits: lines [1, 1] and [1, 1]"), "{err}");
    }
    // The line ranges of numbered hunks may touch as long as their anchors do not; in a CRLF file a hunk over
    // several lines counts by its place in the original text too.
    fs::write(tmp.path().join("w.py"), b"a\r\nb; c\r\nd\r\n").unwrap();
    let (_, r) = compute_blake3(b"a\r\nb; c\r\nd\r\n");
    let hunks = vec![
        EditHunk { start: 1, end: 3, old_anchor: "c\nd".into(), new_text: "C\nD".into() },
        EditHunk { start: 1, end: 2, old_anchor: "a\nb".into(), new_text: "A\nB".into() },
    ];
    let out = prepare_edit(tmp.path(), "w.py", hunks, &r).unwrap().after_bytes;
    assert_eq!(out, b"A\r\nB; C\r\nD\r\n".to_vec());

    // 3. Mixed CRLF and LF: only the match changes, every other byte stays as it is.
    let mixed: &[u8] = b"a\r\nb\nc = 1\r\nd\ne\r\n";
    fs::write(tmp.path().join("e.py"), mixed).unwrap();
    let (h, r) = resolve_edit_args(tmp.path(), "e.py", json!([{"old": "c = 1", "new": "c = 2"}]), None).unwrap();
    let out = prepare_edit(tmp.path(), "e.py", h, &r).unwrap().after_bytes;
    assert_eq!(out, b"a\r\nb\nc = 2\r\nd\ne\r\n".to_vec());
    // An `old` written with LF that spans an LF and a CRLF line changes just these two lines.
    let (h, r) = resolve_edit_args(tmp.path(), "e.py", json!([{"old": "b\nc = 1\nd", "new": "B\nD"}]), None).unwrap();
    let out = prepare_edit(tmp.path(), "e.py", h, &r).unwrap().after_bytes;
    assert!(out.starts_with(b"a\r\n") && out.ends_with(b"e\r\n"), "{:?}", String::from_utf8_lossy(&out));
    assert_eq!(fs::read(tmp.path().join("e.py")).unwrap(), mixed);

    // 4. An `old` that ends with a multi-byte character must not panic; the last line is the one of that character.
    fs::write(tmp.path().join("z.md"), "标题\n第一行。\n第二行”\n尾\n").unwrap();
    let (h, r) = resolve_edit_args(tmp.path(), "z.md", json!([{"old": "第一行。", "new": "改过。"}]), None).unwrap();
    assert_eq!((h[0].start, h[0].end), (2, 2));
    assert_eq!(prepare_edit(tmp.path(), "z.md", h, &r).unwrap().after_bytes, "标题\n改过。\n第二行”\n尾\n".as_bytes());
    let (h, _) =
        resolve_edit_args(tmp.path(), "z.md", json!([{"old": "第一行。\n第二行”", "new": "x"}]), None).unwrap();
    assert_eq!((h[0].start, h[0].end), (2, 3));
    let (h, _) = resolve_edit_args(tmp.path(), "z.md", json!([{"old": "第一行。\n", "new": "x\n"}]), None).unwrap();
    assert_eq!((h[0].start, h[0].end), (2, 2));
}

#[test]
fn crlf_anchor_starting_with_a_newline_replaces_the_whole_line_break() {
    let tmp = TempDir::new().expect("tempdir");
    let edit = |before: &[u8], new: &str| {
        fs::write(tmp.path().join("n.py"), before).unwrap();
        let (h, r) = resolve_edit_args(tmp.path(), "n.py", json!([{"old": "\nb", "new": new}]), None).unwrap();
        String::from_utf8(prepare_edit(tmp.path(), "n.py", h, &r).unwrap().after_bytes).unwrap()
    };
    assert_eq!(edit(b"a\r\nb\r\nc\r\n", "\nB"), "a\r\nB\r\nc\r\n");
    assert_eq!(edit(b"a\r\nb\r\nc\r\n", " b"), "a b\r\nc\r\n");
    // Mixed line endings: the break at the match stays as it was.
    assert_eq!(edit(b"a\r\nb\nc\n", "\nB"), "a\r\nB\nc\n");
}

#[test]
fn a_string_hunk_is_located_and_a_line_hunk_needs_a_revision() {
    let tmp = TempDir::new().expect("tempdir");
    let initial = b"a = 1\r\nb = 2\r\ndef save():\r\n    pass\r\nb = 2\r\n";
    fs::write(tmp.path().join("s.py"), initial).unwrap();
    let (_, rev) = compute_blake3(initial);
    // A unique string is located and the host takes the rev; an `old` with LF fits a CRLF file.
    let (h, r) = resolve_edit_args(
        tmp.path(),
        "s.py",
        json!({"old": "def save():\n    pass", "new": "def store():\n    return 1"}),
        None,
    )
    .unwrap();
    assert_eq!(r, rev);
    assert_eq!((h[0].start, h[0].end), (3, 4));
    let prepared = prepare_edit(tmp.path(), "s.py", h, &r).unwrap();
    assert_eq!(
        String::from_utf8(prepared.after_bytes).unwrap(),
        "a = 1\r\nb = 2\r\ndef store():\r\n    return 1\r\nb = 2\r\n"
    );
    // An ambiguous string is refused with its line numbers; line hunks can be mixed in; an explicit rev is still checked.
    let err = resolve_edit_args(tmp.path(), "s.py", json!([{"old": "b = 2", "new": "c"}]), None).unwrap_err();
    assert!(err.to_string().contains("exactly once in s.py, found 2 (lines [2, 5]); add"), "{err}");
    for (hunk, reason) in [
        (json!({"old": "", "new": "c"}), "string hunk `old` must be non-empty"),
        (json!({"old": "a = 1"}), "string hunk needs `new` (string)"),
        (json!({"old": "gone", "new": "c"}), "found 0, and no lines of the file are close"),
    ] {
        let err = resolve_edit_args(tmp.path(), "s.py", hunk, None).unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
    for expected_rev in [None, Some(rev.clone())] {
        let empty = resolve_edit_args(tmp.path(), "s.py", json!([]), expected_rev).unwrap_err();
        assert!(empty.to_string().contains("at least one edit hunk"), "{empty}");
    }
    let gone = resolve_edit_args(tmp.path(), "gone.py", json!({"old": "a", "new": "b"}), None).unwrap_err();
    assert!(matches!(gone, ToolsError::NotFound { path } if path == "gone.py"));
    let (h, r2) = resolve_edit_args(
        tmp.path(),
        "s.py",
        json!([{"old": "a = 1", "new": "a = 9"}, {"start": 3, "end": 3, "old_anchor": "save", "new_text": "keep"}]),
        Some(rev.clone()),
    )
    .unwrap();
    assert_eq!((h[0].start, h[1].start, r2.as_str()), (1, 3, rev.as_str()));
    // A line hunk without a rev is refused even then, alone or mixed.
    let mixed = resolve_edit_args(
        tmp.path(),
        "s.py",
        json!([{"old": "a = 1", "new": "a = 9"}, {"start": 3, "end": 3, "old_anchor": "save", "new_text": "keep"}]),
        None,
    )
    .unwrap_err();
    assert!(mixed.to_string().contains("expected_rev"), "{mixed}");
    let line_only = resolve_edit_args(
        tmp.path(),
        "s.py",
        json!([{"start": 3, "end": 3, "old_anchor": "save", "new_text": "keep"}]),
        None,
    )
    .unwrap_err();
    assert!(line_only.to_string().contains("expected_rev"), "{line_only}");
    let (_, r) =
        resolve_edit_args(tmp.path(), "s.py", json!([{"old": "a = 1", "new": "z"}]), Some("deadbeef".into())).unwrap();
    assert!(prepare_edit(
        tmp.path(),
        "s.py",
        vec![EditHunk { start: 1, end: 1, old_anchor: "a = 1".into(), new_text: "z".into() }],
        &r
    )
    .is_err());
}

#[test]
fn prepare_edit_relocates_unique_anchor_after_line_shift() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("shift.py");
    let initial = b"a = 1\r\nb = 2\r\n\r\ndef save():\r\n    pass\r\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);
    // The model takes the def for line 3 (it is line 4); the anchor is unique in the file, so it is found.
    let prepared = prepare_edit(
        tmp.path(),
        "shift.py",
        vec![EditHunk { start: 3, end: 3, old_anchor: "def save():".to_owned(), new_text: "def store():".to_owned() }],
        &rev,
    )
    .expect("unique anchor outside range should relocate");
    assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "a = 1\r\nb = 2\r\n\r\ndef store():\r\n    pass\r\n");
    // A line number past the end is found by its unique anchor as well; an anchor with LF fits a CRLF file.
    let prepared = prepare_edit(
        tmp.path(),
        "shift.py",
        vec![EditHunk {
            start: 40,
            end: 41,
            old_anchor: "def save():\n    pass".to_owned(),
            new_text: "def save():\n    return 1".to_owned(),
        }],
        &rev,
    )
    .expect("out-of-bounds range with unique anchor should relocate");
    assert_eq!(
        String::from_utf8(prepared.after_bytes).unwrap(),
        "a = 1\r\nb = 2\r\n\r\ndef save():\r\n    return 1\r\n"
    );
}

#[test]
fn several_edits_apply_in_any_order_and_only_where_they_fit() {
    let tmp = tempfile::tempdir().unwrap();
    let text = "a\nb\nc\nd";
    fs::write(tmp.path().join("f"), text).unwrap();
    let (_, rev) = compute_blake3(text.as_bytes());
    let edit = |edits: &[(usize, usize, &str, &str)]| {
        let hunk = |&(start, end, old, new): &(usize, usize, &str, &str)| EditHunk {
            start,
            end,
            old_anchor: old.into(),
            new_text: new.into(),
        };
        prepare_edit(tmp.path(), "f", edits.iter().map(hunk).collect(), &rev)
            .map(|prepared| String::from_utf8(prepared.after_bytes).unwrap())
            .map_err(|error| error.to_string())
    };
    // The last anchor ends with the file and stands on another line than the edit says.
    assert_eq!(edit(&[(3, 3, "c", "C\nC2"), (1, 1, "a", "A"), (2, 2, "d", "D")]).unwrap(), "A\nb\nC\nC2\nD");
    // Both edits name line 2, and neither changes it.
    assert_eq!(edit(&[(2, 3, "c", "x"), (1, 2, "a", "y")]).unwrap(), "y\nb\nx\nd");
    // Both anchors have the b, and neither edit changes it.
    assert_eq!(edit(&[(2, 3, "b\nc", "b\nC"), (1, 2, "a\nb", "new\na\nb")]).unwrap(), "new\na\nb\nC\nd");
    for (edits, reason) in [
        (
            &[(2, 3, "b\nc", "x"), (1, 2, "a\nb", "y")][..],
            "overlapping edits: lines [1, 2] and [2, 3] change the same text",
        ),
        // Which of the two comes first is not said.
        (&[(2, 2, "b", "b1\nb"), (2, 3, "b\nc", "b2\nb\nc")], "overlapping edits: lines [2, 2] and [2, 3]"),
        // A second line b could go before or after the first.
        (&[(2, 2, "b", "b\nb"), (1, 2, "a\nb", "a\nB")], "overlapping edits: lines [1, 2] and [2, 2]"),
        (&[], "edits must contain at least one edit hunk"),
        (
            &[(9, 9, "c\nz", "x")],
            "out of bounds for f (total lines: 4); hint: anchor first line found near line(s) [3]",
        ),
        // An empty first line is on every line of the file, which would be no hint.
        (&[(9, 9, "\nz", "x")], "out of bounds for f (total lines: 4); hint: check total_lines and actual_rev_short"),
        (&[(0, 1, "gone", "x")], "edit range [0, 1] out of bounds for f"),
    ] {
        let error = edit(edits).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
    let hunk = || vec![EditHunk { start: 1, end: 1, old_anchor: "a".into(), new_text: "x".into() }];
    let error = prepare_edit(tmp.path(), "f", hunk(), " ").unwrap_err().to_string();
    assert!(error.contains("expected_rev must be non-empty"), "{error}");
    assert!(
        matches!(prepare_edit(tmp.path(), "gone", hunk(), &rev), Err(ToolsError::NotFound { path }) if path == "gone")
    );
}

#[test]
fn prepare_edit_does_not_relocate_ambiguous_anchor() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("dup.txt");
    let initial = b"x\nfoo\ny\nfoo\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);
    let err = prepare_edit(
        tmp.path(),
        "dup.txt",
        vec![EditHunk { start: 1, end: 1, old_anchor: "foo".to_owned(), new_text: "bar".to_owned() }],
        &rev,
    )
    .expect_err("ambiguous anchor must still be rejected");
    assert!(format!("{err:?}").contains("AnchorMismatch") || format!("{err}").contains("anchor mismatch"), "{err:?}");
}

#[test]
fn edit_anchor_uniqueness_counts_overlapping_occurrences() {
    let tmp = TempDir::new().expect("tempdir");
    let initial = b"a\n}\n}\n}\n";
    fs::write(tmp.path().join("o.rs"), initial).unwrap();
    let (_, rev) = compute_blake3(initial);
    let is_mismatch = |err: &ToolsError| {
        format!("{err:?}").contains("AnchorMismatch") || format!("{err}").contains("anchor mismatch")
    };
    // "}\n}" occurs at line 2 and at line 3, overlapping: that is not unique.
    let err = resolve_edit_args(tmp.path(), "o.rs", json!([{"old": "}\n}", "new": "X"}]), None).unwrap_err();
    assert!(err.to_string().contains("found 2"), "{err}");
    let err = prepare_edit(
        tmp.path(),
        "o.rs",
        vec![EditHunk { start: 2, end: 4, old_anchor: "}\n}".into(), new_text: "X".into() }],
        &rev,
    )
    .expect_err("overlapping duplicate anchor must be rejected");
    assert!(is_mismatch(&err), "{err:?}");
    // A CRLF file with an LF anchor takes the fallback for line ends and is refused too, also with a wrong range.
    let crlf = b"a\r\n}\r\n}\r\n}\r\n";
    fs::write(tmp.path().join("c.rs"), crlf).unwrap();
    let (_, rev) = compute_blake3(crlf);
    for (start, end) in [(2, 4), (1, 1)] {
        let err = prepare_edit(
            tmp.path(),
            "c.rs",
            vec![EditHunk { start, end, old_anchor: "}\n}".into(), new_text: "X".into() }],
            &rev,
        )
        .expect_err("overlapping duplicate anchor must be rejected");
        assert!(is_mismatch(&err), "{err:?}");
    }
    assert_eq!(anchor_matches("\u{e9}\u{e9}\u{e9}", "\u{e9}\u{e9}"), (2, vec![0, 2]));
    let (count, sample) = anchor_matches(&"a".repeat(131072), &"a".repeat(65536));
    assert_eq!(count, 65537);
    assert_eq!(sample, vec![0, 1, 2, 3, 4]);
}

#[test]
fn prepare_edit_eol_fallback_mixed_eol_preserves_untouched_lines() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("mixed.txt");
    // Line 1: LF, Line 2: CRLF, Line 3: CRLF, Line 4: LF.
    let initial = b"line1\nline2\r\nline3\r\nline4\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);

    // Slice [1, 3] has 2 CRLF ("line2\r\n", "line3\r\n") and 1 LF ("line1\n") -> dominant CRLF.
    // Matching "line2\nline3" via EOL fallback must preserve line1's LF and line4's LF untouched.
    let prepared = prepare_edit(
        tmp.path(),
        "mixed.txt",
        vec![EditHunk {
            start: 1,
            end: 3,
            old_anchor: "line2\nline3".to_owned(),
            new_text: "line2_new\nline3_new".to_owned(),
        }],
        &rev,
    )
    .expect("mixed EOL slice with unique normalized match should succeed");

    assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "line1\nline2_new\r\nline3_new\r\nline4\n");
}

#[test]
fn prepare_edit_eol_fallback_rejects_ambiguous_normalized_matches() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("dup.txt");
    let initial = b"foo\r\nbar\r\nfoo\r\nbar\r\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);

    let err = prepare_edit(
        tmp.path(),
        "dup.txt",
        vec![EditHunk { start: 1, end: 4, old_anchor: "foo\nbar".to_owned(), new_text: "baz\nqux".to_owned() }],
        &rev,
    )
    .expect_err("multiple normalized matches in [start, end] must still fail");

    assert_eq!(err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    let detail = err.rejection_detail().expect("detail");
    assert_eq!(detail["actual_rev_short"], rev);
}

#[test]
fn prepare_edit_exact_match_preserves_bytes_unchanged() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("exact.txt");
    // Mixed EOL: exact match with LF new_text must NOT be altered to CRLF.
    let initial = b"head\r\ntarget\r\nkeep\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);

    let prepared = prepare_edit(
        tmp.path(),
        "exact.txt",
        vec![EditHunk { start: 1, end: 3, old_anchor: "target\r\n".to_owned(), new_text: "replaced\n".to_owned() }],
        &rev,
    )
    .expect("exact match should succeed");

    assert_eq!(String::from_utf8(prepared.after_bytes).unwrap(), "head\r\nreplaced\nkeep\n");
}

#[test]
fn prepare_edit_anchor_mismatch_includes_rev_and_nearby_match_lines() {
    let tmp = TempDir::new().expect("tempdir");
    let file = tmp.path().join("nearby.txt");
    let initial = b"l1\r\nl2\r\nl3\r\nl4\r\nl5\r\nl6\r\nl7\r\nfn target_fn() {\r\n    body();\r\n}\r\nl11\r\n";
    fs::write(&file, initial).unwrap();
    let (_, rev) = compute_blake3(initial);

    let err = prepare_edit(
        tmp.path(),
        "nearby.txt",
        vec![EditHunk {
            start: 1,
            end: 3,
            // The first line is near line 8, but the whole anchor fits nowhere: no new place is taken, the nearby lines are named.
            old_anchor: "fn target_fn() {\n    missing();".to_owned(),
            new_text: "fn other() {}".to_owned(),
        }],
        &rev,
    )
    .expect_err("anchor that matches nowhere must fail");

    assert_eq!(err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    let detail = err.rejection_detail().expect("detail");
    assert_eq!(detail["match_count"], 0);
    assert_eq!(detail["actual_rev_short"], rev);
    assert_eq!(detail["nearby_match_lines"], json!([8]));
    assert!(err.to_string().contains("hint: anchor first line found near line(s) [8]"), "unexpected message: {err}");
}

#[test]
fn the_diff_of_a_complete_rewrite_takes_bounded_time_and_keeps_every_line() {
    let text = |tag: &str| (0..20_000).map(|i| format!("{tag} {i}\n")).collect::<String>();
    let started = std::time::Instant::now();
    let diff = build_unified_diff("lock.json", &text("old"), &text("new"));
    // The exact diff takes half a minute in a release build, several times that in a debug build.
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    assert_eq!(diff.lines().filter(|line| line.starts_with("-old ")).count(), 20_000);
    assert_eq!(diff.lines().filter(|line| line.starts_with("+new ")).count(), 20_000);
}

#[test]
fn a_read_stops_parsing_at_the_end_line_but_hashes_the_whole_file() {
    let tmp = TempDir::new().expect("tempdir");
    let mut body = String::new();
    for i in 1..=500 {
        body.push_str(&format!("line {i:03}\n"));
    }
    fs::write(tmp.path().join("many.txt"), body.as_bytes()).unwrap();
    let (expected_full, expected_short) = compute_blake3(body.as_bytes());

    let parse_stopped = Arc::new(AtomicUsize::new(0));
    let p_clone = Arc::clone(&parse_stopped);
    let _hook = on_file_step(move |step| {
        if step == "read_line_parse_stopped" {
            p_clone.fetch_add(1, AtomicOrdering::SeqCst);
        }
    });

    let hashed = read_file_with_cancel(
        tmp.path(),
        "many.txt",
        ReadOptions { start: Some(2), end: Some(4), outline_only: false },
        None,
    )
    .unwrap();
    assert_eq!(parse_stopped.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(hashed.content, "line 002\nline 003\nline 004\n");
    assert_eq!(hashed.numbered_content, "2: line 002\n3: line 003\n4: line 004");
    assert_eq!(hashed.total_lines, 500);
    assert_eq!(hashed.blake3, expected_full);
    assert_eq!(hashed.rev_short, expected_short);
}

#[test]
fn atomic_writes_to_one_path_serialize_revision_check_and_rename() {
    use std::sync::mpsc;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.txt");
    fs::write(&path, b"old").unwrap();
    let rev = compute_blake3(b"old").0;
    let (held, holding) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let first = {
        let path = path.clone();
        let rev = rev.clone();
        std::thread::spawn(move || {
            let _hook = on_file_step(move |step| {
                if step == "before_atomic_rename" {
                    held.send(()).unwrap();
                    let _ = resume.recv_timeout(Duration::from_secs(10));
                }
            });
            atomic_write_bytes_cas(&path, Some(&rev), b"first")
        })
    };
    holding.recv_timeout(Duration::from_secs(10)).unwrap();
    let (attempt, attempting) = mpsc::channel();
    let (compared, comparing) = mpsc::channel();
    let alias = dir.path().join(".").join("shared.txt");
    let second = std::thread::spawn(move || {
        let _hook = on_file_step(move |step| {
            if step == "before_atomic_path_lock" {
                attempt.send(()).unwrap();
            }
            if step == "before_atomic_rename" {
                compared.send(()).unwrap();
            }
        });
        atomic_write_bytes_cas(&alias, Some(&rev), b"second")
    });
    attempting.recv_timeout(Duration::from_secs(10)).unwrap();
    let second_checked_early = comparing.recv_timeout(Duration::from_millis(100)).is_ok();
    release.send(()).unwrap();
    first.join().unwrap().unwrap();
    assert!(!second_checked_early, "second writer checked the old revision before the first renamed");
    assert_eq!(second.join().unwrap().unwrap_err().rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fs::read(path).unwrap(), b"first");
}

#[test]
fn the_first_write_into_a_directory_removes_abandoned_temporary_files() {
    let dir = tempfile::tempdir().unwrap();
    let hours_ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    let make = |name: &str, old: bool| {
        let file = fs::File::create(dir.path().join(name)).unwrap();
        if old {
            file.set_modified(hours_ago).unwrap();
        }
    };
    make(".harness-tmp-a.txt-77-1", true);
    make(".harness-tmp-b.txt-78-1", false);
    make("notes.txt", true);
    atomic_write_bytes(&dir.path().join("new.txt"), b"new").unwrap();
    let mut left: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    left.sort();
    assert_eq!(left, [".harness-tmp-b.txt-78-1", "new.txt", "notes.txt"]);
}

#[cfg(unix)]
#[test]
fn unchanged_unix_write_rechecks_revision_without_staging_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unchanged.txt");
    fs::write(&path, b"original").unwrap();
    let expected = compute_blake3(b"original").0;
    let target = path.clone();
    let _hook = on_file_step(move |step| {
        if step == "before_atomic_path_lock" {
            assert_eq!(fs::read_dir(target.parent().unwrap()).unwrap().count(), 1);
            fs::write(&target, b"external").unwrap();
        }
    });
    let result = atomic_write_bytes_cas(&path, Some(&expected), b"original");
    assert_eq!(result.unwrap_err().rejection_code(), Some(RejectionCode::StaleRevision));
    assert_eq!(fs::read(&path).unwrap(), b"external");
}

#[cfg(unix)]
#[test]
fn unix_replacement_stages_private_file_contents_with_private_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.txt");
    fs::write(&path, b"original").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let expected = compute_blake3(b"original").0;
    let root = dir.path().to_owned();
    let _hook = on_file_step(move |step| {
        if step == "before_atomic_path_lock" {
            let temp = fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap())
                .find(|entry| entry.file_name().to_string_lossy().starts_with(".harness-tmp-"))
                .expect("find staged replacement");
            assert_eq!(temp.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    });
    let result = atomic_write_bytes_cas(&path, Some(&expected), b"changed");
    result.unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
}
