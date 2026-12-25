use super::*;

fn slice(path: &str, start_line: u32, end_line: u32, body: &str) -> PrefetchedSlice {
    PrefetchedSlice {
        path: path.into(),
        start_line,
        end_line,
        rev_short: "abc".into(),
        verbatim_lines: body.into(),
        reason: "test".into(),
    }
}

fn read(path: &str, start: Option<u32>, end: Option<u32>) -> ObservedRead {
    ObservedRead { path: path.into(), start_line: start, end_line: end }
}

fn scheduler() -> PrefetchedSlice {
    slice(
        "crates/runtime/src/scheduler.rs",
        440,
        520,
        "fn schedule_wave(\n    let budget = RateLimiterBudget::load(&config);\n}\n",
    )
}

#[test]
fn hot_prefetch_fence_keeps_pre_and_post_swap_observations_once() {
    let old = TurnObservations::default();
    old.begin("run");
    old.record_read_tool_call("read", &json!({"path":"before.rs"}));
    old.record_tool_input(&json!({"key":"before"}));
    let (reads, inputs) = old.at_fence("run");
    // Candidate can abort before GO: obtaining an opaque snapshot must not drain the old logs.
    assert_eq!(old.at_fence("run"), (reads.clone(), inputs.clone()));
    let new = TurnObservations::default();
    new.adopt("run", reads, inputs);
    new.record_read_tool_call("read", &json!({"path":"after.rs"}));
    new.record_tool_input(&json!({"key":"after"}));
    let (all_reads, all_inputs) = new.take("run");
    assert_eq!(all_reads, vec![read("before.rs", None, None), read("after.rs", None, None)]);
    assert_eq!(all_inputs.lines().collect::<Vec<_>>(), vec![r#"{"key":"before"}"#, r#"{"key":"after"}"#]);
    assert_eq!(new.take("run"), (vec![], String::new()));
}

#[test]
fn covered_used_when_final_answer_cites_a_line_inside_the_slice() {
    // Seen in use: slice 440..520, the answer cites scheduler.rs:478, and the file was not read again.
    // Field case: slice 440..520, answer cites scheduler.rs:478, no re-read.
    let report = classify(
        &[scheduler()],
        &[],
        TurnSignals { final_text: "The limiter is applied at scheduler.rs:478-484.", tool_inputs: "" },
    );
    assert_eq!(report.files[0].verdict, Verdict::CoveredUsed);
    assert!(report.files[0].line_reference);
    assert!(report.files[0].identifier_hits.is_empty());
    assert_eq!(report.counts, Counts { covered: 1, covered_used: 1, unused: 0, redundant: 0, miss: 0, miss_file: 0 });
}

#[test]
fn natural_line_references_and_verbatim_code_but_not_names_or_trivia() {
    for text in ["问题在第 478 行。", "See line 478.", "LINE 520", "第440行"] {
        let report = classify(&[scheduler()], &[], TurnSignals { final_text: text, tool_inputs: "" });
        assert_eq!(report.files[0].verdict, Verdict::CoveredUsed, "{text}");
        assert!(report.files[0].line_reference);
    }
    let report = classify(
        &[scheduler()],
        &[],
        TurnSignals { final_text: "原因是 let budget=RateLimiterBudget::load(&config);", tool_inputs: "" },
    );
    assert_eq!(report.files[0].verdict, Verdict::CoveredUsed);
    assert!(report.files[0].code_quote);
    for text in ["scheduler.rs needs a fix", "第 778 行", "line 439", "outline 478", "line 478abc", "}", "fn"] {
        let report = classify(&[scheduler()], &[], TurnSignals { final_text: text, tool_inputs: "" });
        assert_eq!(report.files[0].verdict, Verdict::Unused, "{text}");
    }
    for body in ["", "}", "// meaningful comment();", "# comment = four", "return;"] {
        let report = classify(&[slice("a.rs", 1, 2, body)], &[], TurnSignals { final_text: body, tool_inputs: "" });
        assert_eq!(report.files[0].verdict, Verdict::Unused, "{body}");
    }
}

#[test]
fn covered_used_when_a_slice_identifier_appears_in_tool_arguments() {
    let report = classify(
        &[scheduler()],
        &[],
        TurnSignals {
            final_text: "Done.",
            tool_inputs: r#"{"pattern":"RateLimiterBudget","path":"crates/runtime/src"}"#,
        },
    );
    assert_eq!(report.files[0].verdict, Verdict::CoveredUsed);
    assert_eq!(report.files[0].identifier_hits, vec!["RateLimiterBudget".to_owned()]);
    assert!(!report.files[0].line_reference);
    assert_eq!(report.counts.covered_used, 1);
}

/// The arguments are JSON text: an escape in front of a name does not hide it, and a longer name is another name.
#[test]
fn identifiers_in_tool_arguments_are_whole_words() {
    let hits = |args: Value| {
        let observed = TurnObservations::default();
        observed.begin("run");
        observed.record_tool_input(&args);
        let (_, tool_inputs) = observed.take("run");
        let report = classify(&[scheduler()], &[], TurnSignals { final_text: "", tool_inputs: &tool_inputs });
        report.files[0].identifier_hits.clone()
    };
    assert_eq!(hits(json!({"code": "a();\nschedule_wave();"})), ["schedule_wave"]);
    assert_eq!(hits(json!({"code": r"write('a();\nschedule_wave();')"})), ["schedule_wave"]);
    assert_eq!(hits(json!({"path": r"src\schedule_wave.rs"})), ["schedule_wave"]);
    assert_eq!(hits(json!({"pattern": "reschedule_waves|preconfigured|budgets"})), Vec::<String>::new());
}

#[test]
fn unused_when_neither_a_line_reference_nor_an_identifier_appears() {
    let report = classify(
        &[scheduler()],
        &[],
        TurnSignals { final_text: "Nothing to report.", tool_inputs: r#"{"pattern":"unrelated","path":"web"}"# },
    );
    assert_eq!(report.files[0].verdict, Verdict::Unused);
    assert_eq!(report.counts, Counts { covered: 0, covered_used: 0, unused: 1, redundant: 0, miss: 0, miss_file: 0 });
}

#[test]
fn line_reference_outside_the_slice_does_not_count_as_used() {
    let report = classify(
        &[scheduler()],
        &[],
        TurnSignals { final_text: "See scheduler.rs:778 for the retry path.", tool_inputs: "" },
    );
    assert_eq!(report.files[0].verdict, Verdict::Unused);
}

#[test]
fn keyword_only_slice_body_yields_no_identifier_evidence() {
    let report = classify(
        &[slice("src/a.rs", 1, 20, "return let self mut pub struct impl")],
        &[],
        TurnSignals { final_text: "", tool_inputs: "return let self mut pub struct impl" },
    );
    assert_eq!(report.files[0].verdict, Verdict::Unused);
}

#[test]
fn re_reading_inside_the_slice_is_redundant_not_hit() {
    let report = classify(
        &[scheduler()],
        &[read("crates/runtime/src/scheduler.rs", Some(478), Some(484))],
        TurnSignals::default(),
    );
    assert_eq!(report.files[0].verdict, Verdict::RedundantRead);
    assert_eq!(report.counts, Counts { covered: 0, covered_used: 0, unused: 0, redundant: 1, miss: 0, miss_file: 0 });
    assert!(!report.files[0].line_reference);
}

#[test]
fn reading_outside_the_slice_is_miss() {
    let report = classify(
        &[scheduler()],
        &[
            read("crates/runtime/src/scheduler.rs", Some(478), Some(484)),
            read("crates/runtime/src/scheduler.rs", Some(510), Some(540)),
        ],
        TurnSignals::default(),
    );
    assert_eq!(report.files[0].verdict, Verdict::Miss);
    assert_eq!(report.counts, Counts { covered: 0, covered_used: 0, unused: 0, redundant: 0, miss: 1, miss_file: 0 });
}

#[test]
fn whole_file_read_is_miss_and_flagged_in_the_payload() {
    let report =
        classify(&[scheduler()], &[read("crates/runtime/src/scheduler.rs", None, None)], TurnSignals::default());
    assert_eq!(report.files[0].verdict, Verdict::Miss);
    assert_eq!(report.files[0].whole_file_reads, 1);
    assert_eq!(report.whole_file_reads, 1);
    let payload = report.payload("inp_1", "run_1", "succeeded", None);
    assert_eq!(payload["schema_version"], 2);
    assert_eq!(payload["whole_file_reads"], 1);
    assert!(payload["notes"][0].as_str().unwrap().contains("whole_file_read"));
}

#[test]
fn read_of_another_file_is_miss_file_per_file() {
    let report = classify(
        &[scheduler()],
        &[
            read("crates/runtime/src/scheduler.rs", Some(450), Some(460)),
            read("crates/runtime/src/tower.rs", Some(1), Some(5)),
            read("crates/runtime/src/tower.rs", Some(8), Some(9)),
            read("web/src/app.tsx", None, None),
        ],
        TurnSignals::default(),
    );
    assert_eq!(report.files[0].verdict, Verdict::RedundantRead);
    assert_eq!(report.counts, Counts { covered: 0, covered_used: 0, unused: 0, redundant: 1, miss: 0, miss_file: 2 });
    let tower = report.miss_files.iter().find(|f| f.path.ends_with("tower.rs")).unwrap();
    assert_eq!(tower.reads.len(), 2);
    assert_eq!(tower.whole_file_reads, 0);
    let web = report.miss_files.iter().find(|f| f.path.ends_with("app.tsx")).unwrap();
    assert_eq!(web.whole_file_reads, 1);
    assert_eq!(report.whole_file_reads, 1);
}

#[test]
fn adjacent_slices_are_not_merged_for_containment() {
    let report = classify(
        &[slice("src/a.rs", 10, 20, ""), slice("src/a.rs", 21, 30, "")],
        &[read("src/a.rs", Some(15), Some(25))],
        TurnSignals::default(),
    );
    assert_eq!(report.files[0].verdict, Verdict::Miss);
}

#[test]
fn one_sided_or_inverted_ranges_are_out_of_slice() {
    let slices = [slice("src/a.rs", 10, 40, "")];
    for (start, end) in [(Some(12), None), (None, Some(12)), (Some(30), Some(20)), (Some(0), Some(5))] {
        let report = classify(&slices, &[read("src/a.rs", start, end)], TurnSignals::default());
        assert_eq!(report.files[0].verdict, Verdict::Miss, "range {start:?}..{end:?} must be a miss");
    }
}

#[test]
fn paths_are_normalized_before_matching() {
    let report = classify(
        &[slice("src\\lib.rs", 1, 10, "")],
        &[read(".\\src/lib.rs", Some(2), Some(4))],
        TurnSignals::default(),
    );
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].verdict, Verdict::RedundantRead);
    assert!(report.miss_files.is_empty());
}

#[test]
fn read_tool_call_accepts_read_and_h_read_variants() {
    assert_eq!(read_tool_call("read", &json!({"path":"a.rs","start":3,"end":8})), Some(read("a.rs", Some(3), Some(8))));
    assert_eq!(read_tool_call("h.read", &json!({"path":"a.rs","start":3})), Some(read("a.rs", Some(3), None)));
    assert_eq!(read_tool_call("read", &json!({"path":"a.rs"})), Some(read("a.rs", None, None)));
    assert_eq!(read_tool_call("grep", &json!({"path":"a.rs"})), None);
    assert_eq!(read_tool_call("read", &json!({"start":1,"end":2})), None);
    assert_eq!(
        read_tool_call("read", &json!({"path":"a.rs","outline_only":true})),
        None,
        "outline reads never load body lines"
    );
}

#[test]
fn identifiers_skip_short_tokens_digits_and_keywords() {
    let found = identifiers("fn run() { let x = 1234; parse_config_value(&RateLimiterBudget); }");
    assert!(found.contains(&"parse_config_value"));
    assert!(found.contains(&"RateLimiterBudget"));
    assert!(!found.contains(&"1234"), "all-digit tokens are not identifiers");
    assert!(!found.contains(&"run"), "tokens shorter than 4 chars are skipped");
    assert!(!found.contains(&"let"));
}

#[test]
fn payload_reports_covered_split_and_schema_version() {
    let report = classify(
        &[scheduler(), slice("src/b.rs", 1, 9, "BudgetLedger::new()")],
        &[],
        TurnSignals { final_text: "scheduler.rs:500 is the entry.", tool_inputs: "" },
    );
    assert_eq!(report.counts.covered, 1);
    assert_eq!(report.counts.covered_used, 1);
    assert_eq!(report.counts.unused, 1);
    let payload = report.payload("inp_9", "run_9", "succeeded", None);
    assert_eq!(payload["schema_version"], 2);
    assert_eq!(payload["counts"]["covered"], 1);
    assert_eq!(payload["counts"]["covered_used"], 1);
    assert_eq!(payload["counts"]["unused"], 1);
    assert_eq!(payload["counts"]["redundant"], 0);
    assert_eq!(payload["counts"]["miss"], 0);
    assert_eq!(payload["counts"]["miss_file"], 0);
    assert_eq!(payload["files"][0]["verdict"], "covered_used");
    assert_eq!(payload["files"][1]["verdict"], "unused");
    assert_eq!(payload["notes"].as_array().unwrap().len(), 0);
}

#[test]
fn observations_buffer_records_reads_and_tool_inputs_and_drains_once() {
    let observations = TurnObservations::default();
    observations.begin("run");
    observations.record_read_tool_call("read", &json!({"path":"a.rs","start":5,"end":6}));
    observations.record_read_tool_call("grep", &json!({"pattern":"x"}));
    observations.record_tool_input(&json!({"path":"a.rs","reason":"inspect"}));
    let (reads, inputs) = observations.take("run");
    assert_eq!(reads, vec![read("a.rs", Some(5), Some(6))]);
    assert!(inputs.contains("inspect"));
    let (reads, inputs) = observations.take("run");
    assert!(reads.is_empty());
    assert!(inputs.is_empty());
}

#[test]
fn a_run_keeps_its_observations_while_the_next_one_records() {
    let observations = TurnObservations::default();
    observations.record_read_tool_call("read", &json!({"path":"no-run.rs"}));
    for run in ["run-1", "run-2"] {
        observations.begin(run);
        observations.begin(run);
        observations.record_read_tool_call("read", &json!({"path":run}));
        observations.record_tool_input(&json!({"key":run}));
    }
    assert_eq!(observations.take("run-1"), (vec![read("run-1", None, None)], r#"{"key":"run-1"}"#.into()));
    assert_eq!(observations.take("run-2"), (vec![read("run-2", None, None)], r#"{"key":"run-2"}"#.into()));
    for run in 0..100 {
        observations.begin(&format!("untracked-{run}"));
    }
    assert_eq!(observations.runs().len(), MAX_OBSERVED_RUNS, "runs that nobody settles must not pile up");
}

#[test]
fn summarize_recent_outcomes_computes_net_across_v1_and_v2() {
    let empty = summarize_recent_outcomes(&[]);
    assert_eq!(empty.samples, 0);
    assert_eq!(empty.net, 0);

    let payloads = vec![
        json!({"schema_version": 2, "counts": {"covered": 2, "covered_used": 1, "unused": 1, "redundant": 1, "miss": 2}}),
        json!({"counts": {"unused": 1, "hit": 2, "miss": 0}}),
    ];
    let summary = summarize_recent_outcomes(&payloads);
    assert_eq!(summary.samples, 2);
    assert_eq!(summary.covered, 1);
    assert_eq!(summary.redundant, 3);
    assert_eq!(summary.miss, 2);
    assert_eq!(summary.net, -4);
}
