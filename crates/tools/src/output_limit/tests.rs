use super::*;
use serde_json::{json, Value};

#[test]
fn a_text_over_the_limit_keeps_both_ends_in_whole_characters() {
    let text = "文".repeat(50) + &"字".repeat(51);
    assert_eq!(clip(&text, 101), text);
    assert_eq!(clip(&text, 100), "文".repeat(44) + MARK + &"字".repeat(20));
    assert_eq!(clip_with(&text, 100, READ_MARK).chars().count(), 100);

    // A stream counts bytes, and its pieces end anywhere.
    let captured = |text: &str, cap: usize| {
        let mut capture = Capture::default();
        text.as_bytes().chunks(7).for_each(|piece| capture.push(piece, cap));
        assert_eq!(capture.truncated(), text.len() > cap);
        capture.finish(cap)
    };
    assert_eq!(captured(&text, 303), (text.clone().into_bytes(), false));
    assert_eq!(captured(&text, 100), (("文".repeat(14) + MARK + &"字".repeat(6)).into_bytes(), true));
    // No room for the note: the two ends alone.
    assert_eq!(captured("0123456789abc", 10), (b"0123456abc".to_vec(), true));
}

#[test]
fn a_command_result_too_long_for_a_model_keeps_its_facts_and_both_ends_of_each_stream() {
    for fits in [json!({ "status": "succeeded", "stdout": "a\n" }), json!({ "stdout": "文".repeat(15_987) })] {
        assert_eq!(bash_model_output(&fits.to_string()), fits.to_string());
    }
    let no_object = "x".repeat(16_001);
    assert_eq!(bash_model_output(&no_object), clip(&no_object, 16_000));

    let long = |c: &str| format!("<{}>", c.repeat(40_000));
    for (stdout, stderr, share) in [
        (long("a"), long("b"), 7_700),
        (long("文"), String::new(), 15_400),
        // Control characters take six characters each, so less of them fits.
        (long("\u{1}"), String::new(), 1_925),
    ] {
        let facts = json!({
            "job_id": "j", "status": "failed", "exit_code": 3, "timed_out": false, "cancelled": false,
            "evidence_handle": "e", "stdout_truncated": true, "stderr_truncated": false,
        });
        let with = |more: Value| {
            let mut all = facts.clone();
            all.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            all
        };
        let out = bash_model_output(&with(json!({ "stdout": stdout, "stderr": stderr, "duration_ms": 5 })).to_string());
        assert!(out.chars().count() <= 16_000, "{}", out.chars().count());
        let shown = json!({ "stdout": clip(&stdout, share), "stderr": clip(&stderr, share), "output_truncated": true });
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), with(shown));
    }
}
