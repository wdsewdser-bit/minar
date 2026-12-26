//! What a lookup before a turn collects, and what the model gets to see of it.

use super::test_support::Fixture;
use super::*;

mod agent;
mod decision;

#[test]
fn timing_reports_resolved_path_instead_of_configured_agent_mode() {
    assert_eq!(
        resolved_prefetch_path(
            &Ok(PrefetchDecision::LocalNote { slices: vec![], explicit_files: vec![] }),
            "gemini",
            "agent"
        ),
        "local"
    );
    assert_eq!(resolved_prefetch_path(&Ok(PrefetchDecision::Prefetch { slices: vec![] }), "gemini", "local"), "local");
    assert_eq!(resolved_prefetch_path(&Ok(PrefetchDecision::Pass), "gemini", "agent"), "pass");
    assert_eq!(
        resolved_prefetch_path(&Ok(PrefetchDecision::Skipped { reason: "no files".into() }), "gemini", "agent"),
        "skipped"
    );
    assert_eq!(resolved_prefetch_path(&Err("offline".into()), "gemini", "agent"), "fallback");
    assert_eq!(resolved_prefetch_path(&Ok(PrefetchDecision::Prefetch { slices: vec![] }), "low", "low"), "fallback");
    let t = serde_json::to_value(PrefetchStageTimings {
        prefetch_mode: "agent".into(),
        resolved_path: "local".into(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(t["prefetch_mode"], "agent");
    assert_eq!(t["resolved_path"], "local");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_collects_real_approved_run_code_traceback_and_message_bodies() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src/jobs")).unwrap();
    std::fs::write(root.join("src/jobs/worker.py"), (1..=260).map(|i| format!("# line {i}\n")).collect::<String>())
        .unwrap();
    let msg = Message {
        id: harness_types::MessageId::new("prior"),
        seq: 1,
        role: Role::User,
        blocks: vec![Block::Text { text: "先运行 python src/jobs/worker.py".into() }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    let recent_turns = prefetch_context::prefetch_recent_turns(&[msg]);
    let traceback = "Traceback (most recent call last):\n  File \"C:\\work\\demo\\src\\jobs\\worker.py\", line 252, in dispatch\n    raise RuntimeError('quota exceeded')\nRuntimeError: quota exceeded: total=12 limit=2";
    // Session A gseq 1210: approved execution persists as bash/completed,
    // with failure status and stderr nested inside the output JSON (not state=failed).
    observe_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({"call_id":"session-a-bash","name":"bash","state":"completed","output":json!({"stdout":"","stderr":traceback,"status":"failed","exit_code":1,"timed_out":false}).to_string()}),
        None,
        auth::now_ms(),
    );
    // Also cover API-provider compact tool surfaces which wrap the same result in run_code.
    for (state, output) in [("running", "".to_string()), ("completed", json!({"results":[{"name":"bash","output":{"stdout":"","stderr":traceback,"status":"failed","exit_code":1}}]}).to_string())] {
        observe_event(&f.service.dispatcher,&sid,"tool.state",None,json!({"call_id":"approved-run-code","name":"run_code","state":state,"output":output}),None,auth::now_ms());
    }
    let prefetch_context::PrefetchInputs { hot_files: files, recent_turns: turns, tool_outputs: outputs, .. } =
        collect_prefetch_context(&f.service.store, &sid, &root, &[], false, recent_turns);
    assert!(!files.is_empty());
    assert!(turns.join(" ").contains("先运行 python"));
    assert!(!turns.join(" ").contains("blocks"), "must decode Message JSON");
    assert_eq!(outputs.len(), 2);
    assert!(outputs.iter().all(|s| s.contains("Traceback")));
    let coords = prefetch_stack_seeds(&outputs, &["src/jobs/worker.py".into()]);
    assert_eq!(coords.len(), 1);
    assert!(coords[0].start_line <= 252 && coords[0].end_line >= 252);
    assert!(coords[0].start_line > 200);
    assert!(crate::prefetch_outcome::extract_cited_slices_from_conclusion(
        "无法判断；线索窗口 src/jobs/worker.py:1..80",
        &root,
        &["src/jobs/worker.py".into()]
    )
    .is_empty());
    let long = format!("{}{}", "filler".repeat(3000), traceback);
    assert!(prefetch_output_excerpt(&long).contains("line 252"));
    let wrapped = json!({"results":[{"stdout":"filler".repeat(3000),"stderr":traceback}]}).to_string();
    let wrapped_excerpt = prefetch_output_excerpt(&wrapped);
    assert!(!prefetch_stack_seeds(&[wrapped_excerpt], &["src/jobs/worker.py".into()]).is_empty());
}

#[test]
fn prefetch_invalid_citations_reach_runtime_validation_without_basename_remapping() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("source.rs"), "one\ntwo\n").unwrap();
    let coords = crate::prefetch_outcome::extract_cited_slices_from_conclusion(
        "../source.rs:1 missing.rs:9 source.rs:0 source.rs:8-4",
        dir.path(),
        &["source.rs".into()],
    );
    assert_eq!(coords.len(), 4);
    assert_eq!(coords[0].path, "../source.rs");
    assert_eq!(coords[1].path, "missing.rs");
    assert_eq!(coords[2].start_line, 0);
    assert_eq!((coords[3].start_line, coords[3].end_line), (8, 4));
}

// Observation buffers only see successful read / h.read calls, plus tool arguments for coverage.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_read_tool_calls_are_recorded_for_the_outcome_log() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let body = (1..=60).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    std::fs::write(root.join("source.rs"), &body).unwrap();
    let observations = crate::prefetch_outcome::TurnObservations::default();
    // Disable rationale so the test only covers observation.
    let mut features = HarnessFeatures::ultra_saver();
    features.enable_rationale = false;
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.attach_observations(observations.clone());
    observations.begin("run");
    let ranged = runner
        .execute(
            CallId::new("r1"),
            "read".into(),
            json!({"path":"source.rs","start":10,"end":20}),
            CancellationToken::new(),
        )
        .await;
    assert!(!ranged.is_error, "{}", ranged.output);
    let whole =
        runner.execute(CallId::new("r2"), "h.read".into(), json!({"path":"source.rs"}), CancellationToken::new()).await;
    assert!(!whole.is_error, "{}", whole.output);
    let missed = runner
        .execute(
            CallId::new("r3"),
            "read".into(),
            json!({"path":"missing.rs","start":1,"end":2}),
            CancellationToken::new(),
        )
        .await;
    assert!(missed.is_error, "a failed read must not be recorded");
    let other = runner
        .execute(
            CallId::new("r4"),
            "grep".into(),
            json!({"pattern":"BudgetLedger","path":"source.rs"}),
            CancellationToken::new(),
        )
        .await;
    assert!(!other.is_error, "{}", other.output);
    let (reads, tool_inputs) = observations.take("run");
    assert_eq!(reads.len(), 2, "only successful read/h.read calls are observed: {reads:?}");
    assert_eq!((reads[0].path.as_str(), reads[0].start_line, reads[0].end_line), ("source.rs", Some(10), Some(20)));
    assert_eq!((reads[1].path.as_str(), reads[1].start_line, reads[1].end_line), ("source.rs", None, None));
    assert!(tool_inputs.contains("BudgetLedger"), "tool arguments must be kept for identifier checks");
    let slices = vec![harness_types::PrefetchedSlice {
        path: "source.rs".into(),
        start_line: 1,
        end_line: 40,
        rev_short: "rev".into(),
        verbatim_lines: String::new(),
        reason: "test".into(),
    }];
    let report = crate::prefetch_outcome::classify(&slices, &reads, crate::prefetch_outcome::TurnSignals::default());
    assert_eq!(
        report.files[0].verdict,
        crate::prefetch_outcome::Verdict::Miss,
        "整文件读取无行号，按越界处理: {report:?}"
    );
}

// The event is written only when slices were injected; no-prefetch turns write nothing.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_outcome_event_is_written_only_for_injected_slices() {
    let f = Fixture::new();
    let sid = f.create();
    let read = |path: &str, start: Option<u32>, end: Option<u32>| crate::prefetch_outcome::ObservedRead {
        path: path.into(),
        start_line: start,
        end_line: end,
    };
    let signals = crate::prefetch_outcome::TurnSignals { final_text: "", tool_inputs: "" };
    let slices = vec![harness_types::PrefetchedSlice {
        path: "source.rs".into(),
        start_line: 1,
        end_line: 40,
        rev_short: "rev".into(),
        verbatim_lines: "fn budget_guard() {}".into(),
        reason: "test".into(),
    }];
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_1",
        "run_1",
        "succeeded",
        &[],
        &[read("source.rs", Some(1), Some(2))],
        signals,
        None,
    );
    assert!(f.events(&sid, "prefetch.outcome").is_empty(), "no injection means no event");
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_1",
        "run_1",
        "succeeded",
        &slices,
        &[read("source.rs", Some(5), Some(9)), read("other.rs", None, None)],
        signals,
        None,
    );
    let events = f.events(&sid, "prefetch.outcome");
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(event["schema_version"], 2);
    assert_eq!(event["input_id"], "inp_1");
    assert_eq!(event["run_id"], "run_1");
    assert_eq!(event["turn_status"], "succeeded");
    assert_eq!(event["counts"], json!({"covered":0,"covered_used":0,"unused":0,"redundant":1,"miss":0,"miss_file":1}));
    assert_eq!(event["files"][0]["verdict"], "redundant_read");
    assert_eq!(event["miss_files"][0]["path"], "other.rs");
    assert_eq!(event["whole_file_reads"], 1);
    assert!(!event["notes"].as_array().unwrap().is_empty());
    // No re-read but the answer cites a slice line → covered_used; otherwise unused.
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_2",
        "run_2",
        "succeeded",
        &slices,
        &[],
        crate::prefetch_outcome::TurnSignals { final_text: "see source.rs:12", tool_inputs: "" },
        None,
    );
    write_prefetch_outcome_with_meta(
        &f.service.dispatcher,
        &sid,
        "inp_3",
        "run_3",
        "failed",
        &slices,
        &[],
        signals,
        None,
    );
    let events = f.events(&sid, "prefetch.outcome");
    assert_eq!(events.len(), 3);
    assert_eq!(events[1]["counts"]["covered_used"], 1);
    assert_eq!(events[1]["counts"]["covered"], 1);
    assert_eq!(events[1]["files"][0]["line_reference"], true);
    assert_eq!(events[2]["counts"]["unused"], 1);
    assert_eq!(events[2]["counts"]["covered"], 0);
    assert_eq!(events[2]["turn_status"], "failed");
}

#[test]
fn brief_assembly_includes_user_turns_errors_ledger_candidates_and_seed_clues() {
    let prompt = PrefetchPrompt {
        target: harness_runtime::ResolvedModelTarget {
            provider_id: ProviderId::new("mock"),
            model_id: "low-m".into(),
            alias: None,
            tier: Tier::Low,
            thinking: ThinkingLevel::Off,
        },
        ledger_and_notes: "[constraint] Do not mutate config".into(),
        hot_files: vec![HotFile {
            path: "src/worker.py".into(),
            current_blob_hash: "a".repeat(64),
        }],
        recent_text_turns: vec!["请跑一下 worker".into()],
        recent_tool_outputs: vec![
            "[seq 12 bash failed ERROR=EXIT_1]\nTraceback (most recent call last):\n  File \"src/worker.py\", line 220, in run_job\n    raise RuntimeError(\"boom\")".into(),
        ],
        user_text: "为什么崩溃了？".into(),
    };
    let ranked = vec![(0.92, "src/worker.py".to_owned())];
    let seeds = vec![(
        SliceCoordinate { path: "src/worker.py".into(), start_line: 200, end_line: 230, reason: "seed".into() },
        "def run_job():\n    raise RuntimeError(\"boom\")".to_owned(),
    )];
    let brief = build_prefetch_agent_brief(&prompt, &ranked, &seeds);
    assert!(brief.contains("为什么崩溃了？"));
    assert!(brief.contains("请跑一下 worker"));
    assert!(brief.contains("Traceback"));
    assert!(brief.contains("line 220"));
    assert!(brief.contains("[constraint] Do not mutate config"));
    assert!(brief.contains("src/worker.py (score=0.92)"));
    assert!(brief.contains("仅作线索，勿直接当成结论"));
    assert!(brief.contains("文件:行号"));
    assert!(brief.contains("摘录"));
    assert!(brief.contains("判断"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn recursive_candidate_collection_supports_git_nested_session_files_and_cap() {
    let f = Fixture::new();
    let dir = f._dir.path();
    let run_git = |args: &[&str]| {
        let out = harness_process::command("git").arg("-C").arg(dir).args(args).output().expect("git");
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::create_dir_all(dir.join("src/deep/nested")).unwrap();
    for i in 0..80 {
        std::fs::write(dir.join(format!("src/deep/file_{i:02}.rs")), format!("fn f_{i}() {{}}\n")).unwrap();
    }
    std::fs::write(dir.join("src/deep/nested/crash.rs"), "pub fn crash_entry() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let sid = f.create();
    let collect = |explicit| collect_prefetch_context(&f.service.store, &sid, dir, &[], explicit, vec![]).hot_files;
    assert!(collect(false).is_empty(), "git ls-files alone is not a session workset");
    assert!(!collect(true).is_empty(), "explicit locations still need the git index");

    // Add a session-touched untracked file; it must appear first and nested files must be found.
    std::fs::write(dir.join("src/deep/session_only.rs"), "pub fn touched() {}\n").unwrap();
    let collected = collect_prefetch_candidates(
        dir,
        &["./src/deep/session_only.rs".to_owned(), "src/deep/nested/crash.rs".to_owned()],
        64,
    );
    assert_eq!(collected.len(), 64, "must respect candidate limit");
    assert_eq!(collected[0].path, "src/deep/session_only.rs", "session touched file comes first");
    assert!(collected.iter().any(|h| h.path == "src/deep/nested/crash.rs"), "nested git file must be collected");

    // Non-git fallback also collects recursively beyond 16 root files.
    let nongit = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(nongit.path().join("sub/dir")).unwrap();
    for i in 0..20 {
        std::fs::write(nongit.path().join(format!("root_{i}.txt")), "x").unwrap();
    }
    std::fs::write(nongit.path().join("sub/dir/target.rs"), "fn target() {}").unwrap();
    let fallback_collected = collect_prefetch_candidates(nongit.path(), &[], 64);
    assert!(fallback_collected.iter().any(|h| h.path == "sub/dir/target.rs"));
}

/// Without git nothing else keeps the libraries of a virtual environment out of the list.
#[test]
fn installed_packages_and_build_output_are_no_candidates_without_git() {
    let dir = tempfile::tempdir().unwrap();
    for path in ["src/main.py", ".venv/lib/site.py", "node_modules/pkg/index.js", "target/build.rs", "dist/app.js"] {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    let found = collect_prefetch_candidates(dir.path(), &[], 64).into_iter().map(|f| f.path);
    assert_eq!(found.collect::<Vec<_>>(), ["src/main.py"]);
}

/// `git ls-files` is sorted, so the file of a traceback can be anywhere in the list.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_traceback_finds_its_file_in_a_repository_of_any_size() {
    let f = Fixture::new();
    let sid = f.create();
    let repo = tempfile::tempdir().unwrap();
    let write = |name: &str, body: &str| {
        let path = repo.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    };
    (0..600).for_each(|i| write(&format!("a/{i:03}.py"), "x\n"));
    write("web/jobs/worker.py", &"# line\n".repeat(300));
    for args in [&["init"][..], &["add", "."]] {
        let out = harness_process::command("git").arg("-C").arg(repo.path()).args(args).output().expect("git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let traceback = "Traceback (most recent call last):\n  File \"/srv/app/web/jobs/worker.py\", line 252, in run\nRuntimeError: quota exceeded";
    observe_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({"call_id":"run","name":"bash","state":"completed","output":json!({"stderr":traceback,"exit_code":1}).to_string()}),
        None,
        auth::now_ms(),
    );
    let inputs = collect_prefetch_context(&f.service.store, &sid, repo.path(), &[], false, vec![]);
    let paths: Vec<_> = inputs.hot_files.into_iter().map(|file| file.path).collect();
    assert_eq!(paths.first().map(String::as_str), Some("web/jobs/worker.py"));
    assert_eq!(paths.len(), 64, "the candidates stay limited");
    assert_eq!(prefetch_stack_seeds(&inputs.tool_outputs, &paths).len(), 1);
}

#[test]
fn prefetch_reads_a_candidate_again_only_after_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    let write = |text: &str, time| {
        std::fs::write(&path, text).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
    };
    let hash = || collect_prefetch_candidates(dir.path(), &["a.txt".into()], 1).remove(0).current_blob_hash;
    // Ahead of the clock, so that it stays "just changed" however slow this machine is.
    let now = std::time::SystemTime::now() + Duration::from_secs(3600);
    let hour_ago = now - Duration::from_secs(2 * 3600);
    write("one", hour_ago);
    let one = hash();
    write("two", hour_ago);
    assert_eq!(hash(), one, "the same size and time: the file is not read");
    write("two", hour_ago + Duration::from_secs(1));
    assert_ne!(hash(), one);

    write("one", now);
    assert_eq!(hash(), one);
    write("two", now);
    assert_ne!(hash(), one, "a file that has just changed can change again within one tick of the file clock");
}

/// Reading the candidates can take long, and every session shares the async workers.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_lookup_reads_files_off_the_async_worker() {
    use futures_util::FutureExt;
    let f = Fixture::new();
    let sid = f.create();
    let root = f._dir.path().to_owned();
    std::fs::write(root.join("worker.rs"), "// line\n".repeat(60)).unwrap();
    let router = TierRouter::new(f.service.load_tier_config(&sid, Tier::Low, None).unwrap()).unwrap();
    let model = ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid,
        workspace_root: root,
        timings: Default::default(),
        tool_runner: None,
    };
    let prompt = PrefetchPrompt {
        target: router.active().clone(),
        ledger_and_notes: String::new(),
        hot_files: vec![],
        recent_text_turns: vec![],
        recent_tool_outputs: vec![],
        user_text: "worker.rs:40-44".into(),
    };
    // A read on the async worker always ends within the first poll. One on another thread only wins that race now and then.
    let waiting = (0..20).find_map(|_| {
        let mut decision = Box::pin(model.decision_or_low(prompt.clone()));
        decision.as_mut().now_or_never().is_none().then_some(decision)
    });
    let decision = waiting.expect("the files were read on the async worker");
    let Ok(PrefetchDecision::LocalNote { slices, .. }) = decision.await else { panic!("nothing was found") };
    assert_eq!((slices[0].path.as_str(), slices[0].start_line), ("worker.rs", 40));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_harness_note_is_injected_at_tail_without_mutating_cached_prefix() {
    let f = Fixture::new();
    let sid = f.create();
    let handle = f.service.ensure_session(&sid).unwrap();

    // Turn 1 establishes cached conversation prefix.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "turn 1 reply".into() }]);
    let r1 = handle.submit_turn(TurnRequest::new("hello turn 1")).await.unwrap();
    assert_eq!(r1.assistant_text, "turn 1 reply");

    // Turn 2 attaches a prefetch agent HarnessNote.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "adopted finding".into() }]);
    let r2 = handle
        .submit_turn(
            TurnRequest::new("为什么崩溃了？")
                .with_harness_notes(vec![("harness_runtime".into(), "src/app.rs:210-215 panic root cause".into())]),
        )
        .await
        .unwrap();
    assert_eq!(r2.assistant_text, "adopted finding");

    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let req1 = &reqs[0];
    let req2 = &reqs[1];
    // System prefix and Turn 1 messages stay byte-for-byte identical in Turn 2's prefix.
    assert_eq!(req1.system_layers, req2.system_layers);
    assert_eq!(req1.tools_schema, req2.tools_schema);
    assert_eq!(req2.messages[0].id, req1.messages[0].id);
    assert_eq!(req2.messages[0].role, req1.messages[0].role);
    assert_eq!(req2.messages[0].blocks, req1.messages[0].blocks);
    assert_eq!(req2.messages[1].role, Role::Assistant);
    assert_eq!(req2.messages[2].role, Role::User);
    assert!(matches!(&req2.messages[2].blocks[0], Block::Text { text } if text == "为什么崩溃了？"));
    // Tail message carries Block::HarnessNote.
    let tail = req2.messages.last().unwrap();
    assert_eq!(tail.role, Role::User);
    assert!(
        matches!(&tail.blocks[0], Block::HarnessNote { source, text } if source == "harness_runtime" && text.contains("src/app.rs:210-215"))
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_logs_tool_returns_recent_errors_and_tool_outputs() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    observe_event(
        &f.service.dispatcher,
        &sid,
        "tool.state",
        None,
        json!({
            "call_id": "bash_1",
            "name": "bash",
            "state": "failed",
            "error": "EXIT_1",
            "output": "Traceback: src/app.py:210 ZeroDivisionError",
        }),
        None,
        auth::now_ms(),
    );
    let mut features = HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() };
    features.enable_rationale = false;
    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(
            CallId::new("log_1"),
            "session_logs".into(),
            json!({"only_errors": true, "limit": 10}),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "{}", res.output);
    assert!(res.output.contains("ZeroDivisionError"));
    assert!(res.output.contains("src/app.py:210"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_disabled_skips_collection_and_large_files_are_bounded() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("small.txt"), "small").unwrap();
    std::fs::File::create(root.join("large.bin")).unwrap().set_len(256 * 1024 * 1024).unwrap();
    let files = collect_prefetch_context(&f.service.store, &sid, &root, &[], true, vec![]).hot_files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "small.txt");
    for (features, skip) in [(HarnessFeatures::vanilla_classic(), false), (HarnessFeatures::ultra_saver(), true)] {
        let result = collect_prefetch_bounded(
            &features,
            skip,
            f.service.store.clone(),
            sid.clone(),
            root.clone(),
            Vec::new(),
            false,
            Vec::new(),
            f.service.prefetch_slots.clone(),
        )
        .await;
        assert!(result.hot_files.is_empty());
        assert!(result.ledger_and_notes.is_empty());
        assert!(result.recent_turns.is_empty());
    }
    let permit = f.service.prefetch_slots.clone().acquire_many_owned(2).await.unwrap();
    let result = collect_prefetch_bounded(
        &HarnessFeatures::ultra_saver(),
        false,
        f.service.store.clone(),
        sid,
        root,
        Vec::new(),
        false,
        Vec::new(),
        f.service.prefetch_slots.clone(),
    )
    .await;
    assert!(result.hot_files.is_empty());
    drop(permit);
}
