//! Reading what was cut from a result.

use std::fs;

use harness_tools::{BashOptions, ToolGateway};
use harness_types::HarnessFeatures;
use serde_json::json;

use super::support::Scripts;

/// A script that has the result of a command as `b`. The output of the command is a JavaScript expression.
fn after_output(output: &str, rest: &str) -> String {
    format!("const b = await h.bash({});\n{rest}", json!(format!("node -e \"process.stdout.write({output})\"")))
}

#[test]
fn slices_follow_each_other_and_cut_no_character_in_half() {
    let value = Scripts::new().value(&after_output(
        "'alpha-你好世界-omega'",
        r#"
            const all = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 100 });
            // "alpha-" has 6 bytes and a Chinese character has 3, so 8 bytes end inside the first of them.
            const first = await h.evidence_slice({ ref: b.output_ref.blake3, offset: 0, limit: 8 });
            const second = await h.evidence_slice({ ref: first.ref, offset: first.offset + first.len, limit: 7 });
            const third = await h.evidence_slice({ ref: first.ref, offset: second.offset + second.len, limit: 100 });
            const behind = await h.evidence_slice({ ref: b.output_ref, offset: all.total_len, limit: 10 })
                .catch((e) => ({ code: e.code, message: e.message }));
            return { all, first, second, third, behind };
        "#,
    ));
    let all = &value["all"];
    assert_eq!(all["text"], "alpha-你好世界-omega");
    assert_eq!([&all["eof"], &all["truncated"], &all["clipped"]], [true, false, false]);
    assert_eq!(all["content_type"], "text/plain; charset=utf-8");
    let part = |name: &str| (value[name]["text"].clone(), value[name]["offset"].clone(), value[name]["len"].clone());
    assert_eq!(part("first"), (json!("alpha-"), json!(0), json!(6)));
    assert_eq!(part("second"), (json!("你好"), json!(6), json!(6)));
    assert_eq!(part("third"), (json!("世界-omega"), json!(12), json!(12)));
    assert_eq!([&value["first"]["eof"], &value["third"]["eof"]], [false, true]);
    assert_eq!(value["behind"]["code"], "INVALID_ARGUMENT");
    assert!(value["behind"]["message"].as_str().unwrap().contains("OUT_OF_BOUNDS"));
}

#[test]
fn a_slice_of_output_that_was_not_kept_whole_says_so() {
    let mut scripts = Scripts::new();
    let options = BashOptions { max_capture_bytes: Some(24), ..BashOptions::default() };
    let result = scripts.gateway.bash("echo 0123456789abcdefghijklmnopqrstuvwxyz", options).unwrap();
    assert!(result.stdout_truncated);
    let kept = result.output_ref.unwrap().blake3;
    let slice = scripts.value(&format!("return await h.evidence_slice({{ ref: '{kept}', offset: 0, limit: 64 }})"));
    assert_eq!(slice["truncated"], true);
}

#[test]
fn another_session_does_not_learn_whether_an_output_exists() {
    let mut scripts = Scripts::new();
    let kept = scripts.value(&after_output("'secret'", "return b.output_ref.blake3"));
    let store = scripts.gateway.journal().store().clone();
    let folder = scripts.dir.path().join("other");
    fs::create_dir(&folder).unwrap();
    let mut other = ToolGateway::new(&folder, store, HarnessFeatures::ultra_saver());
    other.bootstrap_session().unwrap();
    let ask = |hash: &str| {
        format!("await h.evidence_slice({{ ref: '{hash}', offset: 0, limit: 16 }}).catch((e) => [e.code, e.message])")
    };
    let code = format!("return [{}, {}]", ask(kept.as_str().unwrap()), ask(&"f".repeat(64)));
    let answers = scripts.runner.exec("other", &code, Some(30_000), None, &mut other).unwrap().value;
    assert_eq!(answers[0][0], "PERMISSION_DENIED");
    assert_eq!(answers[0], answers[1]);
}

#[test]
fn a_slice_has_at_most_8_kib_and_a_damaged_output_is_an_error() {
    let mut scripts = Scripts::new();
    let value = scripts.value(&after_output(
        "'X'.repeat(40000)",
        "return { ref: b.output_ref.blake3, slice: await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 16384 }) }",
    ));
    let slice = &value["slice"];
    assert_eq!([&slice["len"], &slice["total_len"]], [8192, 40_000]);
    assert_eq!([&slice["clipped"], &slice["eof"]], [true, false]);

    let hash = value["ref"].as_str().unwrap();
    let file = scripts.dir.path().join("data/blobs").join(hash);
    let ask = format!(
        "return await h.evidence_slice({{ ref: '{hash}', offset: 0, limit: 64 }}).then(() => 'read', (e) => e.message)"
    );
    fs::write(&file, "Y".repeat(40_000)).unwrap();
    let damaged = scripts.value(&ask);
    assert!(damaged.as_str().unwrap().contains("EVIDENCE_BLOB_CORRUPTED"), "{damaged}");
    fs::remove_file(&file).unwrap();
    let gone = scripts.value(&ask);
    assert!(gone.as_str().unwrap().contains("EVIDENCE_BLOB_MISSING"), "{gone}");
}

#[test]
fn a_handle_reads_from_both_ends_and_a_bare_hash_is_no_handle() {
    let value = Scripts::new().value(&after_output(
        "'alpha-你好世界-omega'",
        r#"
            const handle = b.evidence_handle;
            const tail = await h.evidence_slice({ handle, anchor: "tail", limit: 6 });
            const head = await h.evidence_slice({ handle, anchor: "head", offset: 0, limit: 8 });
            const bare = await h.evidence_slice({ handle: b.output_ref.blake3, offset: 0, limit: 10 }).catch((e) => e.code);
            return { handle, tail, head, bare };
        "#,
    ));
    assert!(value["handle"].as_str().unwrap().starts_with("evh_"));
    let tail = &value["tail"];
    assert_eq!((&tail["anchor"], &tail["text"], &tail["has_more"]), (&json!("tail"), &json!("-omega"), &json!(true)));
    assert_eq!((&value["head"]["text"], &value["head"]["slice_end"]), (&json!("alpha-"), &json!(6)));
    assert_eq!(value["bare"], "INVALID_ARGUMENT");
}

#[test]
fn a_failed_command_shows_both_streams_and_has_a_handle_to_all_of_them() {
    let mut scripts = Scripts::new();
    fs::write(
        scripts.workspace.join("fail.js"),
        "console.log('out'); console.error('at the end'); process.exitCode = 1;\n",
    )
    .unwrap();
    let value = scripts.value(
        r#"
            const b = await h.bash("node fail.js");
            return { b, tail: await h.evidence_slice({ handle: b.evidence_handle, anchor: "tail", limit: 64 }) };
        "#,
    );
    let (result, tail) = (&value["b"], &value["tail"]);
    assert_eq!(result["status"], "failed");
    assert!(result["evidence_handle"].as_str().unwrap().starts_with("evh_"));
    assert!(result["evidence_hint"].as_str().unwrap().contains("evidence_slice"));
    assert!(result["stdout"].as_str().unwrap().contains("out"));
    assert!(result["stderr"].as_str().unwrap().contains("at the end"));
    assert!(tail["text"].as_str().unwrap().contains("at the end"));
    assert_eq!(tail["streams_merged_not_interleaved"], true);
}

#[test]
fn a_handle_whose_output_is_gone_is_answered_and_not_an_error() {
    let mut scripts = Scripts::new();
    let kept = scripts.value(&after_output("'Z'.repeat(40000)", "return [b.output_ref.blake3, b.evidence_handle]"));
    fs::remove_file(scripts.dir.path().join("data/blobs").join(kept[0].as_str().unwrap())).unwrap();
    let slice =
        scripts.value(&format!("return await h.evidence_slice({{ handle: {}, anchor: 'tail', limit: 64 }})", kept[1]));
    assert_eq!([&slice["available"], &slice["has_more"]], [false, false]);
    assert_eq!(slice["error_code"], "EVIDENCE_UNAVAILABLE");
}
