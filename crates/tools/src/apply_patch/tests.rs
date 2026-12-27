use super::*;

#[test]
fn parses_three_operations() {
    let patch = "\n \n*** Begin Patch\n*** Add File: a.txt\n+x\n+y\n*** Delete File: b.txt\n*** Update File: c.txt\n*** Move to: d.txt\n@@ fn main\n ctx\n-old\n+new\n*** End Patch\n\n";
    assert_eq!(patch_paths(patch).unwrap(), ["a.txt", "b.txt", "c.txt", "d.txt"]);
    let ops = parse(patch).unwrap();
    assert_eq!(ops.len(), 3);
    assert_eq!(ops[0], PatchOp::Add { path: "a.txt".into(), content: "x\ny\n".into() });
    match &ops[2] {
        PatchOp::Update { move_to, hunks, .. } => {
            assert_eq!(move_to.as_deref(), Some("d.txt"));
            assert_eq!(hunks[0].header.as_deref(), Some("fn main"));
            assert!(!hunks[0].soft_header);
            assert_eq!(hunks[0].hint_line, None);
            assert_eq!(hunks[0].old, ["ctx", "old"]);
            assert_eq!(hunks[0].new, ["ctx", "new"]);
        }
        _ => panic!(),
    }
}

#[test]
fn parses_unified_diff_headers_without_treating_range_as_context() {
    let ops = parse("*** Begin Patch\n*** Update File: a.js\n@@ -145,7 +145,7 @@\n keep\n-old\n+new\n@@ -21,13 +21,15 @@ function draw()\n a\n-b\n+B\n*** End Patch\n").unwrap();
    let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
    assert_eq!(hunks[0].header, None);
    assert!(hunks[0].soft_header);
    assert_eq!(hunks[0].hint_line, Some(144));
    assert_eq!(hunks[1].header.as_deref(), Some("function draw()"));
    assert!(hunks[1].soft_header);
    assert_eq!(hunks[1].hint_line, Some(20));
}

#[test]
fn unified_diff_header_disambiguates_and_handles_out_of_order_hunks() {
    let mut lines = vec!["// top".to_string(), "let x = 1;".to_string(), "return x;".to_string()];
    for i in 0..46 {
        lines.push(format!("// filler {i}"));
    }
    lines.push("let x = 1;".to_string());
    lines.push("return x;".to_string());
    let src = format!("{}\n", lines.join("\n"));

    let ops = parse(
        "*** Begin Patch\n*** Update File: f.js\n@@ -50,2 +50,2 @@\n-let x = 1;\n+let x = 50;\n return x;\n@@ -2,2 +2,2 @@\n-let x = 1;\n+let x = 2;\n return x;\n*** End Patch\n",
    )
    .unwrap();
    let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
    let out = apply_hunks("f.js", &src, hunks).unwrap();
    let out_lines: Vec<&str> = out.lines().collect();
    assert_eq!(out_lines[1], "let x = 2;");
    assert_eq!(out_lines[49], "let x = 50;");
}

#[test]
fn a_patch_that_cannot_be_read_is_refused_with_the_reason() {
    for (patch, reason) in [
        ("*** Add File: a\n+x\n", "patch must start with '*** Begin Patch'"),
        ("*** Begin Patch\n*** Add File: a\n+x\n", "patch must end with '*** End Patch'"),
        ("*** Begin Patch\n\n*** End Patch", "patch contains no file operations"),
        ("*** Begin Patch\n*** Update File: a\n*** End Patch", "Update File a has no hunks"),
        ("*** Begin Patch\n+x\n*** End Patch", "unexpected line: \"+x\""),
        ("*** Begin Patch\n*** Update File: a\n@@\nx\n*** End Patch", "unexpected line in hunk of a: \"x\""),
    ] {
        let error = parse(patch).unwrap_err().to_string();
        assert!(error.contains(&format!("apply_patch: {reason}")), "{patch:?}: {error}");
        assert_eq!(patch_paths(patch), None, "{patch:?}");
    }
}

fn patched(src: &str, body: &str) -> Result<String, ToolsError> {
    let ops = parse(&format!("*** Begin Patch\n*** Update File: f\n{body}*** End Patch\n")).unwrap();
    let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
    apply_hunks("f", src, hunks)
}

#[test]
fn a_line_that_differs_only_in_spaces_or_typography_is_found() {
    for (src, body, out) in [
        ("a  \nb\n", "-a\n+z\n", "z\nb\n"),
        ("// don\u{2019}t   drop - ok\nnext\n", "-// don't drop — ok\n+// fixed\n", "// fixed\nnext\n"),
    ] {
        assert_eq!(patched(src, body).unwrap(), out);
    }
    assert!(patched("ab\n", "-a b\n+z\n").is_err());
}

/// The message of a refused hunk has what the next patch needs, so that the file need not be read again.
#[test]
fn a_hunk_that_fits_nowhere_shows_the_closest_lines() {
    let numbered = |n: usize| (1..=n).map(|i| format!("line {i}\n")).collect::<String>();
    let twice = numbered(20) + "start\nend\n" + &numbered(20) + "start\nend\n";
    let long = format!("a\n{}\n{}\nd\n", "b".repeat(400), "c".repeat(400));
    let cut = format!("1: a\n2: {}\n...", "b".repeat(400));
    let cases: [(&str, &str, &str, usize, &str); 6] = [
        // The first line that differs, and one line more on both sides.
        (
            "0\nalpha\nbeta\ngamma\ndelta\n5\n",
            " alpha\n-WRONG\n gamma\n",
            " (first mismatch at line 3: expected \"WRONG\", actual \"beta\")",
            2,
            "1: 0\n2: alpha\n3: beta\n4: gamma\n5: delta",
        ),
        // The first line of the hunk may be the wrong one.
        (
            "1\n2\nkept\n4\n",
            "-WRONG\n kept\n",
            " (first mismatch at line 2: expected \"WRONG\", actual \"2\")",
            2,
            "1: 1\n2: 2\n3: kept\n4: 4",
        ),
        // Of two equally good places the one near the line that the header names.
        (
            &twice,
            "@@ -44,2 +44,2 @@\n start\n-WRONG\n",
            " (first mismatch at line 44: expected \"WRONG\", actual \"end\")",
            43,
            "42: line 20\n43: start\n44: end",
        ),
        // The place that the header names counts even if its lines are only similar.
        (
            "1\n2\ndon\u{2019}t  touch\n4\n",
            "@@ -3,2 +3,2 @@\n don't touch\n-WRONG\n",
            " (first mismatch at line 3: expected \"don't touch\", actual \"don\u{2019}t  touch\")",
            3,
            "2: 2\n3: don\u{2019}t  touch\n4: 4",
        ),
        // Blank lines count as well.
        (
            "x\ny\nz\nx\n\nq\n",
            " x\n \n-WRONG\n",
            " (first mismatch at line 6: expected \"WRONG\", actual \"q\")",
            4,
            "3: z\n4: x\n5: \n6: q",
        ),
        (&long, "-a\n-WRONG\n", " (first mismatch at line 2: expected \"WRONG\", actual \"", 1, &cut),
    ];
    for (src, body, note, line, slice) in cases {
        let error = patched(src, body).unwrap_err();
        assert_eq!(error.rejection_code(), Some(RejectionCode::AnchorMismatch));
        let (text, detail) = (error.to_string(), error.rejection_detail().unwrap());
        assert!(text.contains(&format!("; closest match near line {line}{note}")), "{text}");
        assert!(text.ends_with(&format!("\nActual lines:\n{slice}")), "{text}");
        let first = body.lines().find(|l| !l.starts_with("@@")).unwrap()[1..].to_owned();
        let expected =
            json!({ "path": "f", "hunk": 1, "first_line": first, "closest_line": line, "context_slice": slice });
        assert_eq!(*detail, expected);
    }
    // Nothing is similar: the message has no lines to show.
    for src in ["", "a\n"] {
        let error = patched(src, "-gone\n").unwrap_err();
        assert!(error.to_string().ends_with("hunk 1 of f: context not found (first line \"gone\")"), "{error}");
        assert_eq!(*error.rejection_detail().unwrap(), json!({ "path": "f", "hunk": 1, "first_line": "gone" }));
    }
    let error = patched("x\na\nb\na\n", "-x\n+X\n@@\n-a\n+z\n").unwrap_err();
    assert!(error.to_string().contains("hunk 2 of f: context is ambiguous (2 matches at lines 2, 4)"), "{error}");
    assert_eq!(*error.rejection_detail().unwrap(), json!({ "path": "f", "hunk": 2, "match_lines": [2, 4] }));
}

#[test]
fn a_new_file_is_understood_without_some_or_all_of_its_plus_signs() {
    let added = |section: &str| {
        let ops = parse(&format!("*** Begin Patch\n*** Add File: a\n{section}*** Delete File: b\n*** End Patch"));
        match &ops.unwrap()[..] {
            [PatchOp::Add { content, .. }, PatchOp::Delete { .. }] => content.clone(),
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(added("+one\n\n\n+two\n+\n\n"), "one\n\n\ntwo\n\n");
    assert_eq!(added("// one\n\n  two\n"), "// one\n\n  two\n");
    assert_eq!(added(""), "");
    let mixed = parse("*** Begin Patch\n*** Add File: a\n+one\ntwo\n*** End Patch").unwrap_err();
    assert!(mixed.to_string().contains("unexpected line: \"two\""), "{mixed}");
}

#[test]
fn two_patches_in_one_text_are_read_as_one() {
    for between in ["*** End Patch\n", "*** End Patch\n*** Begin Patch\n"] {
        let text =
            format!("*** Begin Patch\n*** Update File: a\n@@\n-x\n+y\n{between}*** Add File: b\n+z\n*** End Patch");
        assert_eq!(parse(&text).unwrap().len(), 2, "{between}");
    }
}

#[test]
fn hunks_with_the_same_lines_take_their_places_in_order() {
    let src = "fn a() {\n    f(1);\n}\nfn b() {\n    f(1);\n}\nfn c() {\n    f(1);\n}\n";
    let hunk = |header: &str, new: &str| format!("@@{header}\n-    f(1);\n+    f({new});\n");
    for first in ["", " fn a() {"] {
        let out = patched(src, &[hunk(first, "2"), hunk("", "3"), hunk("", "4")].concat()).unwrap();
        assert_eq!(out, "fn a() {\n    f(2);\n}\nfn b() {\n    f(3);\n}\nfn c() {\n    f(4);\n}\n");
    }
    // One of them shows the line above as well.
    let shows = |line: &str, new: &str| hunk("", new).replacen("@@\n", &format!("@@\n {line}\n"), 1);
    let two = src.split("fn c").next().unwrap();
    let out = patched(two, &(hunk("", "2") + &shows("fn b() {", "3"))).unwrap();
    assert_eq!(out, "fn a() {\n    f(2);\n}\nfn b() {\n    f(3);\n}\n");
    // The others leave the first hunk more than one place, or lie above it: they do not say which one it means.
    for others in [
        hunk("", "3"),
        hunk(" fn c() {", "3"),
        shows("fn c() {", "3"),
        shows("fn a() {", "3"),
        hunk(" fn a() {", "3") + &hunk("", "4"),
    ] {
        let error = patched(src, &(hunk("", "2") + &others)).unwrap_err().to_string();
        assert!(error.contains("hunk 1 of f: context is ambiguous (3 matches at lines 2, 5, 8)"), "{error}");
    }
}

#[test]
fn an_explicit_header_keeps_its_hunk_out_of_earlier_code() {
    let src = "fn a() {\n    x = 1;\n}\nfn b() {\n    y = 1;\n}\n";
    let err = patched(src, "@@ fn b() {\n-    x = 1;\n+    x = 2;\n").unwrap_err();
    assert_eq!(err.rejection_code(), Some(RejectionCode::AnchorMismatch));
    assert!(err.to_string().contains("context not found below \"fn b() {\""), "{err}");
    // A hunk may repeat the header line, or start above it.
    let out = patched(src, "@@ fn b() {\n }\n fn b() {\n-    y = 1;\n+    y = 2;\n").unwrap();
    assert_eq!(out, src.replace("y = 1", "y = 2"));
}

#[test]
fn stacked_headers_narrow_the_place_step_by_step() {
    let src = "class A:\n    def run():\n        x = 1\nclass B:\n    def run():\n        x = 1\n";
    let out = patched(src, "@@ class B:\n@@     def run():\n-        x = 1\n+        x = 2\n").unwrap();
    assert_eq!(out, "class A:\n    def run():\n        x = 1\nclass B:\n    def run():\n        x = 2\n");
    // Not in B: never reach back into A.
    for inner in ["@@     def gone():", "@@"] {
        let src = "class A:\n    def gone():\n        x = 1\nclass B:\n    pass\n";
        let result = patched(src, &format!("@@ class B:\n{inner}\n-        x = 1\n+        x = 2\n"));
        assert_eq!(result.unwrap_err().rejection_code(), Some(RejectionCode::AnchorMismatch), "{inner}");
    }
}

#[test]
fn added_lines_go_where_the_hunk_says() {
    let src = "a\nb\nc\n";
    assert_eq!(patched(src, "@@ a\n+new\n").unwrap(), "a\nnew\nb\nc\n");
    // git diff -U0 counts lines in the original file, whatever earlier hunks added.
    assert_eq!(patched(src, "@@ -1,0 +2,2 @@\n+1\n+2\n@@ -2,0 +5 @@\n+3\n").unwrap(), "a\n1\n2\nb\n3\nc\n");
    assert_eq!(patched(src, "@@ -0,0 +1 @@\n+top\n").unwrap(), "top\na\nb\nc\n");
    // No place given, or the end asked for.
    assert_eq!(patched(src, "@@\n+end\n").unwrap(), "a\nb\nc\nend\n");
    assert_eq!(patched(src, "@@ a\n+end\n*** End of File\n").unwrap(), "a\nb\nc\nend\n");
    // Line numbers that fit neither the hunk nor the file are no place at all.
    for header in ["@@ -2,3 +2,4 @@", "@@ -9,0 +10 @@"] {
        let result = patched(src, &format!("{header}\n+new\n"));
        assert_eq!(result.unwrap_err().rejection_code(), Some(RejectionCode::AnchorMismatch), "{header}");
    }
    let error = patched(src, "-a\n+A\n@@ -9,0 +10 @@\n+new\n").unwrap_err();
    assert!(error.to_string().contains("hunk 2 of f: only added lines"), "{error}");
    assert_eq!(*error.rejection_detail().unwrap(), json!({ "path": "f", "hunk": 2 }));
    // The next hunk is looked for behind them.
    assert_eq!(patched("x\na\nx\n", "@@ -2,0 +3 @@\n+new\n@@\n-x\n+X\n").unwrap(), "x\na\nnew\nX\n");
}

#[test]
fn loosely_matched_context_stays_as_the_file_has_it() {
    let src = "// don\u{2019}t  touch\n\told();\n    end\n";
    let out = patched(src, " // don't touch\n-old();\n+\tnew();\n end\n").unwrap();
    assert_eq!(out, src.replace("old", "new"));
}
