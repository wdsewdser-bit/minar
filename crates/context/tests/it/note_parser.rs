//! Notes the model writes into its replies.

use std::collections::BTreeSet;

use harness_context::extract_notes_with_seqs;
use harness_types::features::HarnessFeatures;
use harness_types::message::NoteTag;
use serde::Deserialize;

const FIXTURE_NOTES: &str = include_str!("../fixtures/note_parser_cases.json");

#[derive(Deserialize)]
struct NoteFixtureFile {
    cases: Vec<NoteFixtureCase>,
}

#[derive(Deserialize)]
struct NoteFixtureCase {
    name: String,
    enable_inline_notes: bool,
    valid_session_seqs: Vec<u64>,
    input: String,
    expected_notes: Vec<NoteTag>,
    expected_rejection_codes: Vec<String>,
}

#[test]
fn notes_are_read_as_the_fixture_says() {
    let fixture: NoteFixtureFile = serde_json::from_str(FIXTURE_NOTES).expect("parse note fixture");
    for case in fixture.cases {
        let features =
            HarnessFeatures { enable_inline_notes: case.enable_inline_notes, ..HarnessFeatures::ultra_saver() };
        let valid_seqs: BTreeSet<u64> = case.valid_session_seqs.iter().copied().collect();
        let res = extract_notes_with_seqs(&case.input, &features, &valid_seqs);
        assert_eq!(res.notes, case.expected_notes, "case={}", case.name);
        let diag_codes: Vec<String> = res.diagnostics.iter().map(|d| d.code.code_name().to_string()).collect();
        assert_eq!(diag_codes, case.expected_rejection_codes, "case={}", case.name);

        if !case.enable_inline_notes {
            assert_eq!(res.cleaned_text, case.input, "case={}", case.name);
        }
    }
}

#[test]
fn a_lone_backtick_in_a_note_does_not_hide_the_next_note() {
    // The first note holds a lone backtick. Behind it code spans are counted anew, so that the second note is
    // found and the one inside a code span is not.
    let input = concat!(
        "<note kind=\"decision\" evidence=\"1\">勿用 ` 符号</note> ",
        "见 `README.md`，",
        "<note kind=\"progress\" evidence=\"1\">第二条真实笔记</note> ",
        "见 `lib.rs`，",
        "`<note kind=\"constraint\" evidence=\"1\">假笔记</note>`"
    );
    let mut seqs = BTreeSet::new();
    seqs.insert(1);
    let res = extract_notes_with_seqs(input, &HarnessFeatures::ultra_saver(), &seqs);
    assert!(res.diagnostics.is_empty(), "不应有合法 note 被拒: {:?}", res.diagnostics);
    let contents: Vec<&str> = res.notes.iter().map(|n| n.content.as_str()).collect();
    assert_eq!(contents, vec!["勿用 ` 符号", "第二条真实笔记"]);
}
