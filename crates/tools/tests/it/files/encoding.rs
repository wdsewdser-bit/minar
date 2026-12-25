//! Files that are not plain UTF-8 with \n: what an edit keeps of them.

use harness_tools::{compute_blake3, EditHunk, GrepOptions, ReadOptions, ToolGateway, WriteOptions};
use harness_types::HarnessFeatures;

use super::support::{forced, one_hunk, TestFixture};

#[test]
fn a_byte_order_mark_is_kept_in_the_file_but_is_no_part_of_the_first_line() {
    let fx = TestFixture::new();
    fx.seed_file("Program.cs", b"\xEF\xBB\xBFusing System;\r\nclass A {}\r\n");
    let mut gw = fx.gateway();

    let read = gw.read("Program.cs", ReadOptions::default()).unwrap();
    assert_eq!(read.content, "using System;\r\nclass A {}\r\n");
    assert_eq!(read.numbered_content, "1: using System;\n2: class A {}");
    assert_eq!(read.blake3, compute_blake3(&fx.read_disk("Program.cs")).0);
    let hits = gw.grep("^using", GrepOptions::default()).unwrap().matches;
    assert_eq!((hits.len(), hits[0].text.as_str()), (1, "using System;"));

    // The anchor is what the read has shown.
    let hunk = EditHunk { start: 1, end: 1, old_anchor: "using System;".into(), new_text: "using System.IO;".into() };
    let edited = gw.edit("Program.cs", vec![hunk], &read.rev_short).unwrap();
    assert_eq!(fx.read_disk("Program.cs"), b"\xEF\xBB\xBFusing System.IO;\r\nclass A {}\r\n");
    let opts = WriteOptions { expected_rev: Some(edited.after_rev_short), force: false };
    gw.write("Program.cs", &read.content, opts).unwrap();
    assert_eq!(fx.read_disk("Program.cs"), b"\xEF\xBB\xBFusing System;\r\nclass A {}\r\n");
}

#[test]
fn gbk_and_utf16_edits_keep_encoding_and_crlf() {
    let fx = TestFixture::new();
    let mut gw = ToolGateway::new(&fx.workspace_root, fx.open_store(), HarnessFeatures::balanced());
    gw.bootstrap_session().unwrap();
    for (i, bytes) in [
        b"\xd6\xd0\xce\xc4\r\n".to_vec(),
        b"\xff\xfe\x2d\x4e\x87\x65\r\0\n\0".to_vec(),
        b"\xfe\xff\x4e\x2d\x65\x87\0\r\0\n".to_vec(),
        "中文\r\n".as_bytes().to_vec(),
    ]
    .into_iter()
    .enumerate()
    {
        let path = format!("example{i}.txt");
        fx.seed_file(&path, &bytes);
        let read = gw.read(&path, ReadOptions::default()).unwrap();
        assert_eq!(read.content, "中文\r\n");
        gw.edit(&path, one_hunk(1, 1, "中文", "中文\n中文"), &read.rev_short).unwrap();
        let skip = if i == 1 || i == 2 { 2 } else { 0 };
        assert_eq!(fx.read_disk(&path), [&bytes[..], &bytes[skip..]].concat());
        let matches = gw.grep("中文", GrepOptions { path: Some(path.clone()), ..Default::default() }).unwrap();
        assert_eq!(matches.returned_count, 2);
        let rev = gw.read(&path, ReadOptions::default()).unwrap().rev_short;
        gw.write(&path, "中文\n", WriteOptions { expected_rev: Some(rev), ..Default::default() }).unwrap();
        assert_eq!(fx.read_disk(&path), bytes);
        // Without any text only the mark of the encoding is left.
        gw.write(&path, "", forced()).unwrap();
        assert_eq!(fx.read_disk(&path), bytes[..skip]);
    }
}

#[test]
fn a_file_that_is_no_text_is_refused_and_a_search_says_why_it_left_it_out() {
    let fx = TestFixture::new();
    let gw = fx.gateway();
    // Half a character of UTF-16, half a pair, a first byte of GBK without its second.
    for (bytes, skipped) in [
        (&b"\xff\xfea\0b"[..], "unknown text encoding"),
        (b"\xfe\xff\xd8\0", "unknown text encoding"),
        (b"a\x81 \n", "unknown text encoding"),
        (b"a\0b\n", "binary file"),
    ] {
        fx.seed_file("x.dat", bytes);
        let found = gw.grep("a", GrepOptions::default()).unwrap();
        assert_eq!((found.returned_count, found.skipped.len()), (0, 1), "{bytes:?}");
        assert_eq!((found.skipped[0].path.as_str(), found.skipped[0].reason.as_str()), ("x.dat", skipped), "{bytes:?}");
        if skipped != "binary file" {
            let error = gw.read("x.dat", ReadOptions::default()).unwrap_err().to_string();
            assert!(error.contains("Invalid text"), "{bytes:?}: {error}");
        }
    }
}

#[test]
fn a_path_in_the_form_of_the_system_keeps_bom_and_crlf_of_a_chinese_file() {
    // Only Windows takes a backslash for a separator. Elsewhere it is part of a name, for the permission rules too.
    let path = |name: &str| ["src", "nested", name].join(if cfg!(windows) { r"\" } else { "/" });
    let (file, new_file) = (path("中文.rs"), path("新建.txt"));
    let fx = TestFixture::new();
    let bom_crlf = "\u{feff}// 说明：中文注释\r\nfn 值() -> i32 {\r\n    10\r\n}\r\n";
    fx.seed_file("src/nested/中文.rs", bom_crlf.as_bytes());

    let store = fx.open_store();
    let mut gw = ToolGateway::new(&fx.workspace_root, store, HarnessFeatures::balanced());
    let _ = gw.bootstrap_session().expect("bootstrap session");

    let fwd = gw.read("src/nested/中文.rs", ReadOptions::default()).expect("read fwd");
    let back = gw.read(&file, ReadOptions::default()).expect("read in the form of the system");
    assert_eq!(fwd.rev_short, back.rev_short);
    assert_eq!(fwd.numbered_content, back.numbered_content);
    assert_eq!(fwd.total_lines, 4);
    assert!(fwd.numbered_content.contains("说明：中文注释"));

    let _edit =
        gw.edit(&file, one_hunk(3, 3, "    10", "    42"), &back.rev_short).expect("edit in the form of the system");
    let after = fx.read_disk("src/nested/中文.rs");
    assert_eq!(after, "\u{feff}// 说明：中文注释\r\nfn 值() -> i32 {\r\n    42\r\n}\r\n".as_bytes());

    gw.write(&new_file, "第一行\r\n第二行\r\n", WriteOptions::default()).expect("write in the form of the system");
    assert_eq!(fx.read_disk("src/nested/新建.txt"), "第一行\r\n第二行\r\n".as_bytes());
}
