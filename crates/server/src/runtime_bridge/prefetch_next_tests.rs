use super::w11_review_tests::{command, Fixture};
use super::*;
async fn decision_mock(multi: f64, pass: bool) -> (String, tokio::task::JoinHandle<()>) {
    let app=axum::Router::new().route("/v1beta/decisions",axum::routing::post(move |axum::Json(body):axum::Json<Value>|async move {
  let answers:serde_json::Map<String,Value>=body["questions"].as_object().unwrap().iter().map(|(id,q)|(id.clone(),if q["type"]=="noul"{json!({"type":"noul","noul":if id=="multi_hop"{multi}else if pass{0.01}else{0.95}})}else{json!({"type":"score","score":2.0})})).collect();axum::Json(json!({"answers":answers}))
 }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1beta/decisions", listener.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}
fn model(f: &Fixture, sid: &str, root: PathBuf, main: &str) -> ProviderPrefetchModel {
    let features = HarnessFeatures::ultra_saver();
    let mut runner = SessionToolRunner::new(
        sid.into(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    ProviderPrefetchModel {
        registry: f.service.registry.clone(),
        session_id: sid.into(),
        workspace_root: root,
        timings: Arc::new(Mutex::new(PrefetchStageTimings {
            main_model: main.into(),
            input_id: "next".into(),
            ..Default::default()
        })),
        tool_runner: Some(Arc::new(runner)),
    }
}
fn prompt(f: &Fixture, sid: &str, user: &str, outputs: Vec<String>) -> PrefetchPrompt {
    let router =
        TierRouter::new(f.service.load_tier_config(sid, Tier::Low, None).unwrap()).unwrap();
    PrefetchPrompt {
        target: router.active().clone(),
        user_text: user.into(),
        ledger_and_notes: String::new(),
        recent_text_turns: vec![],
        recent_tool_outputs: outputs,
        hot_files: vec![HotFile {
            path: "source.rs".into(),
            current_blob_hash: "a".repeat(64),
        }],
    }
}
fn configure(f: &Fixture, url: String, gate: bool, timeout: u64) {
    let mut c = super::decision_settings_tests::config(url);
    c.prefetch_next = true;
    c.prefetch_cost_gate = gate;
    c.prefetch_subagent_timeout_ms = timeout;
    c.prefetch_prices.insert(
        "test/one".into(),
        harness_providers::prefetch_cost::default_prices()["claude-bridge/claude-haiku-5-5"]
            .clone(),
    );
    f.service.registry.configure_decision(c);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn precise_traceback_line_and_definition_skip_child_even_for_opus() {
    for (user, outputs) in [
        (
            "为什么崩溃了",
            vec!["Traceback:\n File \"source.rs\", line 480, in dispatch".to_owned()],
        ),
        ("source.rs:480 解释", vec![]),
        ("查 dispatch_exact", vec![]),
    ] {
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::write(
            root.join("source.rs"),
            (1..=600)
                .map(|i| {
                    if i == 480 {
                        "fn dispatch_exact() { panic!(); }\n".into()
                    } else {
                        format!("// helper_{i}\n")
                    }
                })
                .collect::<String>(),
        )
        .unwrap();
        let (url, task) = decision_mock(0.1, false).await;
        configure(&f, url, true, 30000);
        let m = model(&f, &sid, root, "claude-bridge/claude-opus-5-5");
        let result = m.decide(prompt(&f, &sid, user, outputs)).await.unwrap();
        assert!(
            matches!(result,PrefetchDecision::LocalNote{ref slices} if slices[0].start_line<=480 && slices[0].end_line>=480),
            "{result:?}"
        );
        assert!(f.events(&sid, "subagent.started").is_empty());
        let es = f.events(&sid, "prefetch.progress");
        assert_eq!(es.last().unwrap()["reason"], "precise_local");
        task.abort();
        let _ = task.await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_price_multi_hop_no_code_and_missing_api_never_spend_child_tokens() {
    for (multi, pass, missing) in [(0.9, false, false), (0.1, true, false), (0.1, false, true)] {
        let f = Fixture::new();
        let sid = f.create();
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        std::fs::write(root.join("source.rs"), "fn node() {}\n").unwrap();
        let (url, task) = decision_mock(multi, pass).await;
        configure(&f, url, true, 30000);
        if missing {
            let mut c = f.service.registry.decision.config();
            c.api_key_env = "MISSING_PREFETCH_NEXT_KEY".into();
            f.service.registry.configure_decision(c);
        }
        let m = model(&f, &sid, root, "test/one");
        let r = m
            .decide(prompt(&f, &sid, "trace callers and configuration", vec![]))
            .await
            .unwrap();
        assert!(matches!(r, PrefetchDecision::Pass));
        assert!(f.events(&sid, "subagent.started").is_empty());
        if !pass && !missing {
            let progress=f.events(&sid,"prefetch.progress");assert_eq!(progress.last().unwrap()["state"],"skipped");assert_eq!(progress.last().unwrap()["input_id"],"next");
            assert_eq!(
                f.events(&sid, "prefetch.cost_estimate")[0]["estimate"]["reason"],
                "main_not_dearer"
            );
        }
        task.abort();
        let _ = task.await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn positive_net_multi_hop_dispatches_and_timeout_continues() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("source.rs"), "fn node() {}\n").unwrap();
    let (url, task) = decision_mock(0.95, false).await;
    configure(&f, url, true, 100);
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(vec![ModelEvent::TextDelta {
            text: "source.rs:1 判断：需查调用链".into(),
        }]);
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    let m = model(&f, &sid, root, "claude-bridge/claude-opus-5-5");
    let r = m
        .decide(prompt(&f, &sid, "trace callers", vec![]))
        .await
        .unwrap();
    assert!(matches!(r,PrefetchDecision::AgentNote(ref a) if a.timed_out));
    assert_eq!(f.events(&sid, "subagent.started").len(), 1);
    assert_eq!(
        f.events(&sid, "prefetch.progress").last().unwrap()["reason"],
        "timeout"
    );
    task.abort();
    let _ = task.await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skip_is_scoped_idempotent_and_does_not_cancel_main() {
    assert!(harness_types::rpc::RpcMethod::ALL.iter().any(|m|m.as_str()=="prefetch.skip"));
    let f = Fixture::new();
    let allow=crate::auth::Allowlist::new(vec!["127.0.0.1:18821".into()],vec!["http://127.0.0.1:18821".into()]).unwrap();
    let rpc_server=crate::Server::new(f.service.store.clone(),allow).unwrap().with_runtime(f.service.clone());
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let m = model(&f, &sid, root, "test/one");
    let mut p = prefetch_next::Progress::new(&m);
    p.agent();
    let call = f.events(&sid, "prefetch.progress").last().unwrap()["call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        f.service
            .prefetch_skip(
                &f.admin,
                command("wrong", json!({"session_id":"other","call_id":call}))
            )
            .unwrap()["skipped"],
        false
    );
    assert!(!p.cancel.is_cancelled());
    let params = command("skip", json!({"session_id":sid,"call_id":call}));
    assert_eq!(
        crate::rpc::dispatch(&rpc_server,&f.admin,"prefetch.skip",params.clone()).await.unwrap()["skipped"],
        true
    );
    assert!(p.cancel.is_cancelled());
    p.finish("skipped", "user");
    assert_eq!(
        f.service.prefetch_skip(&f.admin, params).unwrap()["skipped"],
        true
    );
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(vec![ModelEvent::TextDelta {
            text: "continued".into(),
        }]);
    f.service.turn_send(&f.admin,command("continue",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}))).await.unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "continued");
}
