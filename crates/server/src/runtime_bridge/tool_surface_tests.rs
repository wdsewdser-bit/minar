//! Which tools a model gets, and that a call may come without a rationale.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_saver_publishes_the_spec_of_run_code_with_an_optional_rationale() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("note.txt"), "SPEC_CONTENT\n").unwrap();

    // 1. Missing rationale still allows a real file read.
    std::fs::write(root.join("optional.txt"), "NO_RATIONALE_READ\n").unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("rc-no-rat"),
        name: "run_code".into(),
        input: json!({
            "code": "return (await h.read('optional.txt')).content;"
        }),
    }]);
    // 2. Valid rationale -> reads real file via h.read
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("rc-good"),
        name: "run_code".into(),
        input: json!({
            "code": "return (await h.read('note.txt')).content;",
            "rationale": "Read note.txt via run_code h.read to verify real content"
        }),
    }]);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "done-us".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command("us-1", json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"run"}]})),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "done-us");

    let reqs = f.model.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    for req in &reqs {
        assert_eq!(req.tools_schema["mode"], "compact_2");
        let tools = req.tools_schema["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 12);
        assert_eq!(tools[0]["name"], "run_code");
        assert_eq!(tools[0]["parameters"]["properties"]["background"]["type"], "boolean");
        assert_eq!(tools[1]["name"], "effort");
        assert_eq!(tools[2]["name"], "subagent");
        assert_eq!(tools[3]["name"], "report_blocker");
        assert_eq!(tools[4]["name"], "report_safety_block");
        assert_eq!(tools[5]["name"], "ask_parent");
        assert_eq!(tools[6]["name"], "report");
        assert_eq!(tools[7]["name"], "job");
        assert_eq!(
            tools[8..].iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["context", "ledger_append", "ledger_read", "history"]
        );
    }
    let req_str = serde_json::to_string(&reqs).unwrap();
    assert!(!req_str.contains("MISSING_RATIONALE"));
    assert!(req_str.contains("NO_RATIONALE_READ"));
    assert!(req_str.contains("SPEC_CONTENT"));

    // 3. Disable enable_rationale -> run_code without rationale succeeds
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new({
            let mut feat = HarnessFeatures::ultra_saver();
            feat.enable_rationale = false;
            feat
        })),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(CallId::new("rc-norat"), "run_code".into(), json!({"code": "return 7 * 6;"}), CancellationToken::new())
        .await;
    assert!(!res.is_error, "expected ok without rationale, got: {}", res.output);
    let parsed: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(parsed["value"], 42);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_writes_its_programs_as_text_tells_its_progress_in_words() {
    let f = Fixture::new();
    let model = harness_providers::chatgpt::persistent::MODEL;
    f.service.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    f.service.registry.chatgpt.set_test_account("owner");
    for (thinking, by_tool) in [("medium", false), ("persistent", true)] {
        let create =
            json!({"workspace_id":"isolated", "explicit_model":format!("chatgpt/{model}"), "thinking":thinking});
        let sid = f.service.session_create(&f.admin, command(&format!("create-{thinking}"), create)).unwrap()
            ["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "done".into() }]);
        let turn = json!({"session_id":sid, "skip_prefetch":true, "content":[{"type":"text","text":"run"}]});
        f.service.turn_send(&f.admin, command(&format!("turn-{thinking}"), turn)).await.unwrap();
        f.finalized(&sid).await;
        let request = f.model.requests.lock().unwrap().pop().unwrap();
        assert_eq!(request.thinking.as_str(), thinking);
        let offered = request.tools_schema["tools"].as_array().unwrap();
        assert_eq!(offered.iter().any(|tool| tool["name"] == "report"), by_tool, "{thinking}");
        let prompt = &request.system_layers[0];
        let progress = prompt.lines().find(|line| line.starts_with("[REPORT_SPEC]")).expect("a line about progress");
        assert_eq!(progress.contains("调用一次 report"), by_tool, "{thinking}: {progress}");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_tools_execute_each_call_with_missing_short_or_supplied_rationale() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    for (i, rationale) in
        [None, Some(""), Some("short"), Some("Append a marker to confirm this call ran.")].into_iter().enumerate()
    {
        let mut args = json!({"cmd":format!("echo marker-{i} >> rationale-count.txt")});
        if let Some(rationale) = rationale {
            args["rationale"] = json!(rationale);
        }
        let name = if i % 2 == 0 { "bash" } else { "h.bash" };
        let result =
            runner.execute(CallId::new(format!("optional-{i}")), name.into(), args, CancellationToken::new()).await;
        assert!(!result.is_error, "{}", result.output);
        let contents = std::fs::read_to_string(root.join("rationale-count.txt")).unwrap();
        assert_eq!(
            contents.lines().map(str::trim).collect::<Vec<_>>(),
            (0..=i).map(|j| format!("marker-{j}")).collect::<Vec<_>>()
        );
    }
    assert!(f.events(&sid, "permission.requested").is_empty());
}

#[test]
fn rationale_is_optional_in_both_tool_surfaces_regardless_of_thinking_strip() {
    for mut features in [HarnessFeatures::ultra_saver(), HarnessFeatures::balanced()] {
        for enabled in [true, false] {
            features.enable_rationale = enabled;
            let schema = harness_types::features::tool_surface_for_features(&features);
            for tool in schema["tools"].as_array().unwrap() {
                let required = tool["parameters"]["required"].as_array().cloned().unwrap_or_default();
                if matches!(
                    tool["name"].as_str(),
                    Some("effort" | "report" | "report_blocker" | "report_safety_block" | "ask_parent")
                ) {
                    assert!(!required.iter().any(|x| x == "rationale"));
                    continue;
                }
                assert!(!required.iter().any(|x| x == "rationale"));
                assert_eq!(tool["parameters"]["properties"]["rationale"]["type"], "string");
                assert!(tool["parameters"]["properties"]["rationale"]["minLength"].is_null());
            }
        }
    }
}
