use super::super::test_support::{command as cmd, Fixture};
use super::*;
use automation::WorkflowAutomation;

async fn save(f: &Fixture, id: &str, enabled: bool, limit: u8) -> Result<Value> {
    f.service
        .features_set(
            &f.admin,
            cmd(
                id,
                json!({"scope":"machine",
        "auto_makefun":{"enabled":enabled,"limit":limit}}),
            ),
        )
        .await
}
fn create(f: &Fixture, id: &str) -> String {
    let makefun = WorkflowAutomation::from_makefun_settings(&Settings::default(), Some(f.admin.id.clone()));
    let session = cmd(id, json!({"workspace_id":"isolated", "policy_id":"auto_approve"}));
    f.service.create_session(&f.admin, session, Some(&makefun)).unwrap()["session_id"].as_str().unwrap().into()
}

#[test]
fn legacy_settings_and_blank_root_use_harness_home() {
    let expected = std::path::absolute(harness_process::harness_home().unwrap().join("makefun")).unwrap();
    for raw in [
        json!({"enabled":false,"limit":3}),
        json!({"enabled":false,"limit":3,"root":null}),
        json!({"enabled":false,"limit":3,"root":"  "}),
    ] {
        let cfg = Settings::parse(&raw).unwrap();
        assert_eq!(cfg.root, None);
        assert_eq!(
            (cfg.main_model.as_ref(), cfg.main_effort, cfg.subagent_model.as_ref(), cfg.subagent_effort),
            (None, None, None, None)
        );
        assert_eq!(cfg.effective_root().unwrap(), expected);
    }
    assert!(Settings::parse(&json!({"enabled":true,"limit":3,"root":"relative"})).is_err());
}

#[harness_fixture_test::test]
async fn ordinary_default_uses_last_tier_but_never_persistent_or_ultra() {
    let f = Fixture::new();
    let previous = json!({"baseline_tier":"high","baseline_effort":"persistent","tier_auto":true,"effort_auto":true});
    let raw = previous.to_string();
    f.service.store.write_with(move |tx,_| {
        tx.execute("INSERT OR REPLACE INTO meta(key,value_json) VALUES('auto_selection:last',?1)",[raw])?;
        tx.execute("UPDATE tier_binding SET primary_model_id='two',default_thinking='low' WHERE tier='high' AND scope='machine'",[])?;
        Ok(())
    }).unwrap();
    let sid = create(&f, "ordinary");
    let event = &f.events(&sid, "session.created")[0];
    assert_eq!(event["backend"], "test");
    assert_eq!(event["model"], "two");
    assert_eq!(event["thinking"], "low");
    assert_eq!(event["ultra"], false);
    assert_eq!(
        event["auto_tier_selection"],
        json!({"baseline_tier":"high","baseline_effort":"low","tier_auto":false,"effort_auto":false})
    );
    assert_eq!(json!(auto_selection::last(&f.service.store)), previous);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let target = &runner.child_override.as_ref().unwrap().target;
    assert_eq!(target.model_id, "two");
    assert_eq!(target.default_thinking, ThinkingLevel::Low);
}

#[harness_fixture_test::test]
async fn first_launch_uses_first_ready_tier_when_med_is_unavailable() {
    let f = Fixture::new();
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute(
                "UPDATE tier_binding SET primary_provider_id='unconfigured' WHERE tier='med' AND scope='machine'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let sid = create(&f, "fallback");
    assert_eq!(f.events(&sid, "session.created")[0]["baseline_tier"], "low");
}

fn register_claude_models(f: &Fixture) {
    f.service.registry.register(ProviderEntry {
        id: "anthropic".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["claude-opus-5-5".into(), "claude-haiku-5-5".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
}

#[harness_fixture_test::test]
async fn unsupported_routes_skip_before_session_creation_and_explain_why() {
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    register_claude_models(&f);
    for (id, patch, expected) in [
        ("haiku", json!({"main_model":"anthropic/claude-haiku-5-5","main_effort":"xhigh"}), "xhigh"),
        ("persistent", json!({"main_effort":"persistent"}), "persistent"),
        ("missing", json!({"main_model":"test/not-in-pool"}), "test/not-in-pool"),
        ("child", json!({"subagent_model":"test/two","subagent_effort":"persistent"}), "Subagent: "),
    ] {
        let mut cfg = json!({"enabled":true,"limit":2,"root":dir.path()});
        cfg.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
        f.service
            .features_set(&f.admin, cmd(id, json!({"scope":"machine","auto_makefun":cfg})))
            .await
            .map(|_| ())
            .expect_err("invalid settings must not be saved");
        assert_ne!(json!(settings(&f.service.store).unwrap()), cfg);
        // Simulate an older installation that already persisted an invalid route.
        let raw = json!({"auto_makefun":cfg,"makefun_owner":f.admin.id}).to_string();
        f.service.store.write_with(move |tx,_| {
            tx.execute("INSERT OR REPLACE INTO config_entry(scope,owner_id,revision,body_json) VALUES('machine','default',1,?1)",[raw])?; Ok(())
        }).unwrap();
        assert_eq!(f.service.launch_makefun().await.unwrap_err().message, "MAKEFUN_UNSUPPORTED_ROUTE");
        let status = f.restart().features_get(json!({})).unwrap();
        assert!(status["auto_makefun"]["last_skip"].as_str().unwrap().contains(expected));
        assert_eq!(f.service.session_list(json!({})).unwrap()["items"], json!([]));
    }
    assert!(f.model.requests.lock().unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_routes_reach_main_and_child_requests() {
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    register_claude_models(&f);
    let cfg = json!({"enabled":true,"limit":2,"root":dir.path(),"main_model":"anthropic/claude-opus-5-5","main_effort":"high",
        "subagent_model":"test/one","subagent_effort":"low"});
    f.service.features_set(&f.admin, cmd("explicit", json!({"scope":"machine","auto_makefun":cfg}))).await.unwrap();
    let read = f.service.features_get(json!({})).unwrap();
    for field in ["main_model", "main_effort", "subagent_model", "subagent_effort"] {
        assert_eq!(read["auto_makefun"][field], cfg[field]);
    }
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("delegate"),
            name: "subagent".into(),
            input: json!({"task":"inspect the workspace","background":false,"model":"test/two","thinking":"high"}),
        }],
        vec![ModelEvent::TextDelta { text: "child done".into() }],
        vec![ModelEvent::TextDelta { text: "main done".into() }],
    ]);
    f.service.launch_makefun().await.unwrap();
    let list = f.service.session_list(json!({})).unwrap();
    let sid = list["items"][0]["session_id"].as_str().unwrap();
    assert_eq!(f.finalized(sid).await["text"], "main done");
    let requests = f.model.requests.lock().unwrap();
    let receipt = serde_json::to_string(&requests.last().unwrap().messages).unwrap();
    assert!(receipt.contains("test/one") && receipt.contains("thinking=low") && receipt.contains("context=fresh"));
    let main = &requests[0];
    assert_eq!(
        (main.provider_id.as_str(), main.model_id.as_str(), main.thinking),
        ("anthropic", "claude-opus-5-5", ThinkingLevel::High)
    );
    let child = requests.iter().find(|r| r.session_id.as_str() != sid).unwrap();
    assert_eq!(
        (child.provider_id.as_str(), child.model_id.as_str(), child.thinking),
        ("test", "one", ThinkingLevel::Low)
    );
}

#[harness_fixture_test::test]
async fn custom_root_survives_restart_and_controls_workspace_and_prompt() {
    let f = Fixture::new();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("custom workspace");
    std::fs::create_dir_all(root.join(".auto")).unwrap();
    std::fs::write(root.join(".auto/prompt.md"), "custom opening text").unwrap();
    let cfg = json!({"enabled": true, "limit": 2, "root":root});
    f.service.features_set(&f.admin, cmd("custom", json!({"scope":"machine","auto_makefun":cfg}))).await.unwrap();
    let state = f.restart().features_get(json!({"scope":"machine"})).unwrap();
    assert_eq!(state["auto_makefun"]["root"], json!(root));
    assert_eq!(state["auto_makefun"]["effective_root"], json!(root));
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "ok".into() }]);
    f.service.launch_makefun().await.unwrap();
    let list = f.service.session_list(json!({})).unwrap();
    let row = &list["items"][0];
    assert_eq!(
        std::fs::canonicalize(row["workspace_path"].as_str().unwrap()).unwrap().parent().unwrap(),
        std::fs::canonicalize(&root).unwrap()
    );
    let sid = row["session_id"].as_str().unwrap();
    f.finalized(sid).await;
    assert_eq!(f.events(sid, "input.enqueued")[0]["text"], "custom opening text");
    save(&f, "clear", false, 2).await.unwrap();
    assert_eq!(
        settings(&f.service.store).unwrap().effective_root().unwrap(),
        Settings::default().effective_root().unwrap()
    );
}

#[harness_fixture_test::test]
async fn hourly_enable_restart_and_missed_hours() {
    let f = Fixture::new();
    let rt = &f.service;
    let now = auth::now_ms();
    let boundary = next_hour(&rt.store, now).unwrap();
    assert!(now < boundary && boundary <= now + HOUR);
    assert_eq!(next_hour(&rt.store, boundary - 1).unwrap(), boundary);
    assert!(!due(boundary - 1, boundary));
    assert!(due(boundary + 25, boundary));
    assert!(!due(boundary + HOUR * 3, boundary));
    assert_eq!(settings(&rt.store).unwrap(), Settings { enabled: false, limit: 3, root: None, ..Settings::default() });
    assert!(!rt.claim_makefun(now, true).unwrap());
    for n in [0, 11] {
        assert!(save(&f, &format!("bad-{n}"), true, n).await.is_err());
    }
    save(&f, "enable", true, 10).await.unwrap();
    assert!(rt.claim_makefun(now, false).unwrap());
    let restarted = f.restart();
    assert_eq!(json!(settings(&restarted.store).unwrap()), json!({"enabled":true,"limit":10}));
    let status = restarted.features_get(json!({})).unwrap();
    assert!(status["auto_makefun"]["next_hour_ms"].as_i64().unwrap() > now);
    assert_eq!(status["auto_makefun"]["running"], 0);
    assert!(!restarted.claim_makefun(now, false).unwrap());
    save(&f, "limit", true, 2).await.unwrap();
    assert!(!rt.claim_makefun(now, false).unwrap());
    assert!(!restarted.claim_makefun(boundary + 2 * HOUR + 1000, false).unwrap());
    assert!(rt.claim_makefun(boundary + 3 * HOUR, true).unwrap());
    assert!(!restarted.claim_makefun(boundary + 3 * HOUR, true).unwrap());
    save(&f, "off", false, 1).await.unwrap();
    assert!(!rt.claim_makefun(boundary + 4 * HOUR, true).unwrap());
    save(&f, "on", true, 1).await.unwrap();
    assert!(rt.claim_makefun(boundary + 4 * HOUR, false).unwrap());
}

#[harness_fixture_test::test]
async fn count_active_roots_only_and_consume_full_slot() {
    let f = Fixture::new();
    save(&f, "enable", true, 2).await.unwrap();
    let a = create(&f, "a");
    let b = create(&f, "b");
    let other = f.create();
    let rt = &f.service;
    rt.store.write_with(move |tx,_| {
        for sid in [a,other] {
            tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
                  VALUES (?1,?1,1,'med','test','one','medium','running','{}','{}',1)",[sid])?;
        }
        Ok(())
    }).unwrap();
    let now = auth::now_ms();
    assert!(rt.claim_makefun(now, false).unwrap(), "one running automatic session leaves room");
    let pending = turns::PendingSubmission::new(rt.pending_submissions.clone(), b);
    assert!(!rt.claim_makefun(now + HOUR, true).unwrap());
    drop(pending);
    assert!(!rt.claim_makefun(now + HOUR, true).unwrap(), "full slot is not retried");
    assert!(rt.claim_makefun(now + 2 * HOUR, true).unwrap());
}

#[test]
fn exact_marker_lines() {
    for text in ["[auto-makefun:none]", "报告\r\n  [auto-makefun:done] \r\n尾注"] {
        assert!(has_completion_marker(text));
    }
    for text in ["", "[auto-makefun:other]", "例：[auto-makefun:none]", "[auto-makefun:done]!"] {
        assert!(!has_completion_marker(text));
    }
}

#[harness_fixture_test::test]
async fn archive_only_internal_origin_and_show_in_directory() {
    let f = Fixture::new();
    save(&f, "configure", false, 3).await.unwrap();
    let auto = create(&f, "auto");
    let manual = f
        .service
        .session_create(&f.admin, cmd("user", json!({"workspace_id":"isolated","origin":"auto_makefun"})))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let directory = f.service.session_list(json!({})).unwrap();
    assert!(directory["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["session_id"] == auto && s["origin"] == "auto_makefun"));
    for sid in [&manual, &auto] {
        f.service.archive_automation_session(sid.clone(), format!("run-{sid}")).await.unwrap();
        assert!(
            !sessions::is_archived(&f.service.store, sid).unwrap() // neither session has a completed automatic opening
        );
    }
}

#[harness_fixture_test::test]
async fn recovery_only_archives_unattended_automatic_openings() {
    let f = Fixture::new();
    save(&f, "configure", false, 3).await.unwrap();
    let sid = create(&f, "auto");
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "[auto-makefun:none]".into() }]);
    f.service
        .turn_send(
            &f.admin,
            cmd(
                "makefun-send-start",
                json!({"session_id":sid,"content":[{"type":"text","text":"start"}],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let recovered = f.restart().recover_archives().unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].0, sid);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "[auto-makefun:done]".into() }]);
    f.service
        .turn_send(
            &f.admin,
            cmd("human", json!({"session_id":sid,"content":[{"type":"text","text":"go on"}],"skip_prefetch":true})),
        )
        .await
        .unwrap();
    f.service.archive_automation_session(sid.clone(), recovered[0].1.clone()).await.unwrap();
    assert!(!sessions::is_archived(&f.service.store, &sid).unwrap());
}

/// Each automation has markers of its own.
#[harness_fixture_test::test]
async fn a_restart_archives_the_finished_runs_of_every_automation() {
    let f = Fixture::new();
    let audit = json!({ "id": "audit", "name": "Audit", "completion_markers": ["[audit:done]"] });
    let audit: WorkflowAutomation = serde_json::from_value(audit).unwrap();
    let mut started = vec![];
    for (id, answer) in [("done", "All is well.\n [audit:done]"), ("open", "[auto-makefun:done]")] {
        let session = cmd(id, json!({ "workspace_id": "isolated", "policy_id": "auto_approve" }));
        let session = f.service.create_session(&f.admin, session, Some(&audit)).unwrap();
        let sid = session["session_id"].as_str().unwrap().to_owned();
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: answer.into() }]);
        let opening = json!({
            "session_id": sid, "content": [{ "type": "text", "text": "start" }], "skip_prefetch": true,
        });
        f.service.turn_send(&f.admin, cmd(&format!("automation-send-{id}"), opening)).await.unwrap();
        f.finalized(&sid).await;
        started.push(sid);
    }
    let recovered = f.restart().recover_archives().unwrap();
    assert_eq!(recovered.iter().map(|(sid, _)| sid).collect::<Vec<_>>(), [&started[0]]);
    let (sid, run) = recovered[0].clone();
    f.service.archive_automation_session(sid.clone(), run).await.unwrap();
    assert!(sessions::is_archived(&f.service.store, &sid).unwrap());
}

#[harness_fixture_test::test]
async fn successful_reply_reaches_archive_worker_even_after_disable() {
    let f = Fixture::new();
    save(&f, "configure", false, 3).await.unwrap();
    let sid = create(&f, "auto");
    let service = f.service.clone();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(async move {
        service.run_automations(rx).await;
    });
    f.model
        .scripts
        .lock()
        .unwrap()
        .push_back(vec![ModelEvent::TextDelta { text: "报告\n[auto-makefun:done]".into() }]);
    f.service
        .turn_send(
            &f.admin,
            cmd(
                "makefun-send-turn",
                json!({"session_id":sid,"content":[{"type":"text","text":"test"}],"skip_prefetch":true}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    f.until("the archived session", || sessions::is_archived(&f.service.store, &sid).unwrap()).await;
    stop.send(true).unwrap();
    worker.await.unwrap();
}

#[harness_fixture_test::test]
async fn third_child_waits_and_non_automatic_sessions_are_unlimited() {
    let f = Fixture::new();
    let auto = create(&f, "auto");
    let other = f.create();
    let slots = {
        let live = f.service.sessions.lock().unwrap();
        assert!(live[&other].session_tool_runner.child_slots.is_none());
        live[&auto].session_tool_runner.child_slots.clone().unwrap()
    };
    let first = slots.try_acquire().unwrap();
    let _second = slots.try_acquire().unwrap();
    let third = slots.acquire();
    tokio::pin!(third);
    assert!(futures_util::poll!(&mut third).is_pending());
    drop(first);
    assert!(futures_util::poll!(&mut third).is_ready());
}
