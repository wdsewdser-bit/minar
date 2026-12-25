//! Calls that go on as jobs: when they are detached, and what stops them.

use super::*;

#[tokio::test]
async fn auto_background_keeps_the_same_execution_and_explicit_cancel_still_works() {
    struct LongTool {
        jobs: harness_tools::JobRegistry,
        launches: Arc<AtomicU64>,
        finish: Arc<tokio::sync::Notify>,
    }
    impl ToolRunner for LongTool {
        fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
            Some(self.jobs.clone())
        }
        fn execute(
            &self,
            _: CallId,
            name: String,
            args: Value,
            cancel: CancellationToken,
        ) -> BoxFuture<ToolExecResult> {
            let launches = self.launches.clone();
            let finish = self.finish.clone();
            Box::pin(async move {
                let attempt = launches.fetch_add(1, Ordering::SeqCst) + 1;
                assert!(args["timeout_ms"].as_u64().unwrap() > 600_000);
                assert!(args.get("foreground_wait_ms").is_none() && args.get("background").is_none());
                jobs::RUNNING_JOB.with(|job| job.progress.push(b"build started"));
                tokio::select! {
                    _ = cancel.cancelled() => jobs::failure("worker cancelled"),
                    _ = finish.notified() => ToolExecResult::ok_readonly(format!("{name} result from launch {attempt}")),
                }
            })
        }
    }
    let srv = BridgeMcpServer::with_auto_background(std::time::Duration::from_millis(120));
    let temp = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(temp.path())).unwrap();
    store.write_with(|tx, _| {
        tx.execute_batch("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('work','.','.',0);
                INSERT INTO stream(id,kind) VALUES('jobs','session');
                INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                    VALUES('jobs','work','Jobs','test','m','{}','{}','{}','idle',0,0);
                INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                    VALUES('origin-bash','jobs',1,'med','test','m','medium','succeeded','{}','{}',0),
                          ('origin-run_code','jobs',1,'med','test','m','medium','succeeded','{}','{}',0);")?;
        Ok(())
    }).unwrap();
    let registry = harness_tools::JobRegistry::new(Some(store.clone()));
    registry.attach_session(harness_types::SessionId::new("jobs"), None);
    let runner = Arc::new(LongTool { jobs: registry, launches: Default::default(), finish: Default::default() });
    let token = srv.register_session("jobs", PathBuf::from("."), runner.clone()).unwrap();
    srv.set_image_delivery("jobs", Some(store.clone()), false);
    let schema = harness_types::features::tool_surface(harness_types::features::ToolSurfaceMode::Compact2);
    let catalog =
        srv.pin_catalog("jobs", &schema, CatalogOptions { effort: false, jobs: true, claude_sdk: false }).unwrap();
    let run_code = catalog.tools.iter().find(|tool| tool["name"] == "run_code").unwrap();
    assert_eq!(run_code["inputSchema"]["properties"]["foreground_wait_ms"]["maximum"], 600_000);
    assert!(catalog
        .tools
        .iter()
        .any(|tool| tool["name"] == "job" && tool["inputSchema"]["properties"]["wait_ms"]["type"] == "integer"));
    let (url, _, _) = srv.session_env("jobs").unwrap();
    let addr = url.trim_start_matches("http://").trim_end_matches("/mcp/tool");
    let post = |request: Value| {
        let token = &token;
        async move {
            let (http, body) =
                tokio::time::timeout(std::time::Duration::from_secs(30), raw_post(addr, token, &request.to_string()))
                    .await
                    .unwrap();
            assert_eq!(http, 200, "{body}");
            serde_json::from_str::<Value>(&body).unwrap()
        }
    };
    let invoke = |request: Value| {
        let response = post(request);
        async move {
            let response = response.await;
            assert_eq!(response["ok"], true, "{response}");
            serde_json::from_str::<Value>(response["output"].as_str().unwrap()).unwrap()
        }
    };
    // Keep the omitted-field cases. A strict-schema caller also sends false alongside
    // a soft wait: that must use the supplied wait, not strict foreground or the default.
    for (name, wait, strict_schema) in
        [("bash", None, false), ("run_code", Some(60), false), ("run_code", Some(180), true)]
    {
        let parent = CancellationToken::new();
        let native = CancellationToken::new();
        srv.set_bridge_turn("jobs", format!("origin-{name}"), &parent, native.clone(), None);
        let mut args = json!({"cmd":"build","code":"console.log('build')"});
        let should_cancel = name == "run_code";
        if let Some(ms) = wait {
            args["foreground_wait_ms"] = json!(ms);
        }
        if strict_schema {
            args["background"] = json!(false);
        }
        let result = invoke(json!({"tool":name,"arguments":args})).await;
        assert_eq!(result["background"], true);
        assert_eq!(result["foreground_timed_out"], true);
        assert_eq!(result["timed_out"], true);
        assert_eq!(result["promoted"], true);
        assert_eq!(result["detach_reason"], "foreground_timeout");
        assert_eq!(result["origin_run_id"], format!("origin-{name}"));
        assert_eq!(result["output_summary"], "build started");
        assert!(!srv.tool_activity("jobs").is_active(), "detached job must not pause another turn");
        assert!(result["elapsed_ms"].as_u64().unwrap() >= wait.unwrap_or(120));
        let id = result["job_id"].as_str().unwrap().to_owned();
        parent.cancel();
        native.cancel();
        srv.set_bridge_turn(
            "jobs",
            format!("follow-{name}"),
            &CancellationToken::new(),
            CancellationToken::new(),
            None,
        );
        let status = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"status"}})).await;
        assert_eq!(status["job"]["state"], "running");
        let bounded = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"wait","wait_ms":1}})).await;
        assert_eq!(bounded["wait_timed_out"], true);
        assert_eq!(bounded["job"]["state"], "running");
        if should_cancel {
            let requested = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"cancel"}})).await;
            assert_eq!(requested["cancellation_requested"], true);
        }
        let request = invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"wait"}}));
        let result = if should_cancel {
            request.await
        } else {
            let activity = srv.tool_activity("jobs");
            let observe = async {
                tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    while !activity.is_active() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
                runner.finish.notify_one();
            };
            let (result, ()) = tokio::join!(request, observe);
            assert!(!activity.is_active());
            result
        };
        assert_eq!(result["job"]["state"], if should_cancel { "cancelled" } else { "succeeded" });
        assert_eq!(result["output"], if should_cancel { "worker cancelled" } else { "bash result from launch 1" });
        assert!(store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());
    }
    assert_eq!(runner.launches.load(Ordering::SeqCst), 3);
    let parent = CancellationToken::new();
    srv.set_bridge_turn("jobs", "origin-run_code".into(), &parent, CancellationToken::new(), None);
    // A wait budget next to background:true is the auto-promoting foreground wait, not an error.
    assert!(jobs::dispatch(
        runner.clone(),
        None,
        &CallId::new("combo"),
        "run_code",
        &mut json!({"code":"return 'held'","background":true,"foreground_wait_ms":180}),
        CancellationToken::new(),
        std::time::Duration::from_millis(1)
    )
    .await
    .is_some_and(|(r, _)| !format!("{r:?}").contains("cannot be combined")));
    assert_eq!(runner.launches.load(Ordering::SeqCst), 3);
    let explicit = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        invoke(json!({"tool":"run_code",
        "arguments":{"code":"return 'held'","background":true}})),
    )
    .await
    .unwrap();
    assert_eq!(explicit["detach_reason"], "explicit");
    assert_eq!(explicit["timed_out"], false);
    assert_eq!(explicit["promoted"], false);
    let id = explicit["job_id"].as_str().unwrap();
    let wait_cancel = CancellationToken::new();
    let query = json!({"job_id":id,"action":"wait"});
    let pending = jobs::control(Some(&store), "jobs", &runner.jobs, &query, wait_cancel.clone());
    tokio::pin!(pending);
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(std::future::Future::poll(pending.as_mut(), cx).is_pending()))
            .await
    );
    wait_cancel.cancel();
    assert!(pending.await.is_error);
    assert_eq!(
        invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"status"}})).await["job"]["state"],
        "running"
    );
    assert_eq!(
        invoke(json!({"tool":"job","arguments":{"job_id":id,"action":"cancel"}})).await["cancellation_requested"],
        true
    );
    assert_eq!(invoke(json!({"tool":"job","arguments":query})).await["job"]["state"], "cancelled");
    assert_eq!(runner.launches.load(Ordering::SeqCst), 4);

    let unavailable =
        Arc::new(LongTool { jobs: Default::default(), launches: Default::default(), finish: Default::default() });
    let turn = jobs::TurnJobs::new("origin-run_code".into(), &parent);
    for mut args in [
        json!({"background":true}),
        json!({"background":false,"foreground_wait_ms":1}),
        json!({"background":true,"foreground_wait_ms":1}),
        json!({"foreground_wait_ms":0}),
    ] {
        let (error, _) = jobs::dispatch(
            unavailable.clone(),
            Some(&turn),
            &CallId::new("invalid"),
            "run_code",
            &mut args,
            CancellationToken::new(),
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(error.is_error, "{}", error.output);
    }
    for (runner, scope, available) in
        [(runner.clone(), None, false), (unavailable.clone(), Some(&turn), false), (runner.clone(), Some(&turn), true)]
    {
        let mut args = json!({"background":false,"timeout_ms":600001});
        let (error, _) = jobs::dispatch(
            runner,
            scope,
            &CallId::new("over-limit"),
            "run_code",
            &mut args,
            CancellationToken::new(),
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap();
        assert!(error.is_error);
        assert_eq!(error.output.contains("background:true"), available, "{}", error.output);
        if !available {
            assert!(error.output.contains("split the work"), "{}", error.output);
        }
    }
    assert_eq!(unavailable.launches.load(Ordering::SeqCst), 0);
    srv.shutdown();
}

fn bg_store(origins: &[&str]) -> (tempfile::TempDir, harness_store::Store) {
    let temp = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(temp.path())).unwrap();
    let runs = origins
        .iter()
        .map(|o| format!("('{o}','jobs',1,'med','test','m','medium','succeeded','{{}}','{{}}',0)"))
        .collect::<Vec<_>>()
        .join(",");
    store.write_with(move |tx, _| {
        tx.execute_batch(&format!("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('work','.','.',0);
                INSERT INTO stream(id,kind) VALUES('jobs','session');
                INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
                    VALUES('jobs','work','Jobs','test','m','{{}}','{{}}','{{}}','idle',0,0);
                INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                    VALUES {runs};"))?;
        Ok(())
    }).unwrap();
    (temp, store)
}

struct HangingTool {
    jobs: harness_tools::JobRegistry,
    honor_cancel: bool,
}

impl ToolRunner for HangingTool {
    fn bridge_job_registry(&self) -> Option<harness_tools::JobRegistry> {
        Some(self.jobs.clone())
    }
    fn execute(&self, _: CallId, _: String, _: Value, cancel: CancellationToken) -> BoxFuture<ToolExecResult> {
        let honor = self.honor_cancel;
        Box::pin(async move {
            if honor {
                cancel.cancelled().await;
                jobs::failure("cancelled")
            } else {
                let _program = jobs::RUNNING_JOB.with(|job| job.execution.start_until(std::time::Instant::now()));
                std::future::pending().await
            }
        })
    }
}

#[tokio::test]
async fn background_run_code_lifetime_watchdog_times_out_a_job_that_ignores_cancel() {
    let (_temp, store) = bg_store(&["origin-hang"]);
    let registry = harness_tools::JobRegistry::new(Some(store.clone()));
    registry.attach_session(harness_types::SessionId::new("jobs"), None);
    let runner = Arc::new(HangingTool { jobs: registry, honor_cancel: false });
    let parent = CancellationToken::new();
    let turn = jobs::TurnJobs::new("origin-hang".into(), &parent);
    let mut args = json!({"code":"await h.bash('sleep 999')","background":true,"timeout_ms":100});
    let (receipt, detached) = jobs::dispatch(
        runner.clone(),
        Some(&turn),
        &CallId::new("hang"),
        "run_code",
        &mut args,
        CancellationToken::new(),
        std::time::Duration::from_secs(300),
    )
    .await
    .unwrap();
    assert!(detached && !receipt.is_error, "{}", receipt.output);
    let id = serde_json::from_str::<Value>(&receipt.output).unwrap()["job_id"].as_str().unwrap().to_owned();
    let query = json!({"job_id":id,"action":"wait"});
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        jobs::control(Some(&store), "jobs", &runner.jobs, &query, CancellationToken::new()),
    )
    .await
    .unwrap();
    let result: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(result["job"]["state"], "timed_out", "{result}");
    assert!(result.to_string().contains("lifetime limit"), "{result}");
    assert!(runner.jobs.is_settled(&harness_types::JobId::new(&id)));
    assert!(store.get_job_notification(&format!("notif-job-{id}")).unwrap().is_some());
}

#[tokio::test]
async fn cancel_background_stops_only_jobs_of_the_stopped_run() {
    let (_temp, store) = bg_store(&["origin-a", "origin-b"]);
    let registry = harness_tools::JobRegistry::new(Some(store.clone()));
    registry.attach_session(harness_types::SessionId::new("jobs"), None);
    let runner = Arc::new(HangingTool { jobs: registry, honor_cancel: true });
    let srv = BridgeMcpServer::new();
    srv.register_session("jobs", PathBuf::from("."), runner.clone()).unwrap();
    let parent = CancellationToken::new();
    let mut ids = Vec::new();
    for origin in ["origin-a", "origin-b"] {
        let turn = jobs::TurnJobs::new(origin.into(), &parent);
        let mut args = json!({"code":"await h.bash('sleep 999')","background":true});
        let (receipt, _) = jobs::dispatch(
            runner.clone(),
            Some(&turn),
            &CallId::new(format!("call-{origin}")),
            "run_code",
            &mut args,
            CancellationToken::new(),
            std::time::Duration::from_secs(300),
        )
        .await
        .unwrap();
        ids.push(harness_types::JobId::new(
            serde_json::from_str::<Value>(&receipt.output).unwrap()["job_id"].as_str().unwrap(),
        ));
    }
    let only_a = std::collections::HashSet::from(["origin-a".to_owned()]);
    assert!(srv.cancel_background("jobs", Some(&only_a)).await.unwrap());
    assert_eq!(runner.jobs.get(&ids[0]).unwrap().state, harness_tools::JobState::Cancelled);
    assert_eq!(runner.jobs.get(&ids[1]).unwrap().state, harness_tools::JobState::Running);
    assert!(srv.cancel_background("jobs", None).await.unwrap());
    assert_eq!(runner.jobs.get(&ids[1]).unwrap().state, harness_tools::JobState::Cancelled);
}
