use super::*;

#[test]
fn parses_three_operations() {
    let ops = parse("*** Begin Patch\n*** Add File: a.txt\n+x\n+y\n*** Delete File: b.txt\n*** Update File: c.txt\n*** Move to: d.txt\n@@ fn main\n ctx\n-old\n+new\n*** End Patch\n").unwrap();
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
fn rejects_missing_markers() {
    assert!(parse("*** Add File: a\n+x\n").is_err());
}

#[test]
fn trailing_whitespace_fallback_and_ambiguity() {
    let h = |old: &[&str], new: &[&str]| Hunk {
        old: old.iter().map(|s| s.to_string()).collect(),
        new: new.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    assert_eq!(apply_hunks("f", "a  \nb\n", &[h(&["a"], &["z"])]).unwrap(), "z\nb\n");
    let amb = apply_hunks("f", "a\nb\na\n", &[h(&["a"], &["z"])]).unwrap_err();
    assert!(amb.to_string().contains("lines 1, 3"), "{amb}");
    let miss = apply_hunks("f", "alpha\nbeta\ngamma\n", &[h(&["alpha", "WRONG", "gamma"], &["z"])]).unwrap_err();
    assert!(miss.to_string().contains("closest match near line 1"), "{miss}");
    assert!(miss.to_string().contains("2: beta"), "{miss}");
}

#[test]
fn loose_unicode_and_whitespace_fallback_matches_unique_line() {
    let h = Hunk { old: vec!["// don't drop — ok".into()], new: vec!["// fixed".into()], ..Default::default() };
    let out = apply_hunks("f", "// don\u{2019}t   drop - ok\nnext\n", &[h]).unwrap();
    assert_eq!(out, "// fixed\nnext\n");
}

fn patched(src: &str, body: &str) -> Result<String, ToolsError> {
    let ops = parse(&format!("*** Begin Patch\n*** Update File: f\n{body}*** End Patch\n")).unwrap();
    let PatchOp::Update { hunks, .. } = &ops[0] else { panic!() };
    apply_hunks("f", src, hunks)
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
}

#[test]
fn loosely_matched_context_stays_as_the_file_has_it() {
    let src = "// don\u{2019}t  touch\n\told();\n    end\n";
    let out = patched(src, " // don't touch\n-old();\n+\tnew();\n end\n").unwrap();
    assert_eq!(out, src.replace("old", "new"));
}
