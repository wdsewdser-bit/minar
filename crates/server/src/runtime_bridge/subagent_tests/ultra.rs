//! Children that are members of an Ultra team.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_review_subagents_share_prefix_with_fresh_context_and_tail_perspective() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    f.service
        .session_update(
            &f.admin,
            command(
                "ultra-on",
                json!({
                    "session_id": sid, "expected_seq": f.seq(&sid), "patch": { "ultra": true }
                }),
            ),
        )
        .await
        .unwrap();

    let shared_brief = "请审查 crates/server/src/usage.rs 的变更逻辑，确认不存在空值或时间解析遗漏。";
    provider.push_low(tool_call_events(
        "rev-sec",
        "subagent",
        json!({"background": false, "brief": shared_brief, "perspective": "security", "allow_write": false}),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "security ok".into() }]);
    provider.push_low(tool_call_events(
        "rev-bnd",
        "subagent",
        json!({"background": false, "brief": shared_brief, "perspective": "边界与并发", "allow_write": false}),
    ));
    provider.push_med(vec![ModelEvent::TextDelta { text: "boundary ok".into() }]);
    provider.push_low(vec![ModelEvent::TextDelta { text: "reviews complete".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "ultra-review-dispatch",
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": "run ultra review"}]
                }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(f.finalized(&sid).await["text"], "reviews complete");

    let reqs = provider.take_requests();
    let child_reqs: Vec<&PreparedRequest> = reqs.iter().filter(|r| r.run_id.as_str().contains("subagent")).collect();
    assert_eq!(child_reqs.len(), 2);

    // 1. Clean context: fresh system layers are identical across reviewers and exclude parent's Ultra suffix.
    assert_eq!(child_reqs[0].system_layers, child_reqs[1].system_layers);
    assert!(!child_reqs[0].system_layers.iter().any(|l| l.contains("Ultra 模式 · 编排规则")));

    // 2. Shared brief prefix is identical; perspective difference appears only at the tail.
    let prompt0 = match &child_reqs[0].messages[0].blocks[0] {
        Block::Text { text } => text.as_str(),
        _ => panic!("expected text"),
    };
    let prompt1 = match &child_reqs[1].messages[0].blocks[0] {
        Block::Text { text } => text.as_str(),
        _ => panic!("expected text"),
    };
    assert!(prompt0.starts_with(shared_brief));
    assert!(prompt1.starts_with(shared_brief));
    assert!(prompt0.contains("[审查视角：安全（security）]"));
    assert!(prompt1.contains("[审查视角：边界与并发（boundary_concurrency）]"));
    assert_eq!(prompt0.find(shared_brief), Some(0));
    assert_eq!(prompt1.find(shared_brief), Some(0));
    assert!(prompt0.find("[审查视角：").unwrap() > shared_brief.len());
    assert!(prompt1.find("[审查视角：").unwrap() > shared_brief.len());

    // 3. Recorded subagent.started events confirm fresh context.
    let started: Vec<Value> = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 2);
    assert_eq!(started[0]["context"], "fresh");
    assert_eq!(started[1]["context"], "fresh");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_dispatch_snapshots_actual_route_and_resume_never_reapplies_defaults() {
    let (f, provider, sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [&root],
            )?;
            Ok(())
        })
        .unwrap();
    // The synthetic runner is invoked directly; a real request registers its channel before tools run.
    f.service.registry.agy_mcp().set_team_access(&sid, true, false, false);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let admit = |call: &str, args: Value| {
        runner.dispatch_subagent(CallId::new(call), args, CancellationToken::new(), Some(RunId::new("synthetic-board")))
    };
    // The report of a card wakes its parent, and each step of that turn sets the team access of the session anew.
    // A card dispatched in the middle of the turn would be refused.
    async fn completed(f: &Fixture, parent: &str, result: ToolExecResult) -> String {
        assert!(!result.is_error, "{}", result.output);
        let id = result.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
        let reports = "SELECT COUNT(*) FROM job_notification WHERE session_id=?1";
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.service.registry.subagent_runs.lock().unwrap().contains_key(&id)
                || f.service
                    .store
                    .read_with(|db| Ok(db.query_row(reports, [parent], |r| r.get::<_, usize>(0))?))
                    .unwrap()
                    > f.events(parent, "run.finished").len()
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("synthetic child settled");
        id
    }
    let snapshots = |id: &str| {
        f.service
            .store
            .read_with(|db| {
                let mut q = db.prepare(
                    "SELECT json_array(json_extract(spec_json,'$.tier'),json_extract(spec_json,'$.provider_id'),
            json_extract(spec_json,'$.model_id'),json_extract(spec_json,'$.thinking')) FROM job
            WHERE kind='subagent' AND json_extract(spec_json,'$.child_id')=?1 ORDER BY rowid",
                )?;
                let rows = q.query_map([id], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap()
    };
    let first = completed(&f, &sid, admit("new", json!({"kind":"one_shot","task":"First synthetic card"})).await).await;
    let low = json!(["low", "tiered", "model-low", "off"]).to_string();
    let med = json!(["med", "tiered", "model-med", "medium"]).to_string();
    let high = json!(["high", "tiered", "model-high", "high"]).to_string();
    assert_eq!(snapshots(&first), [low.as_str()]);
    // A mutable child-session selector isn't the historical job's actual selector.
    let mutable = first.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET backend_id='other',model_id='different',active_tier='xhigh',current_thinking='high',
            settings_json=json_set(settings_json,'$.tier','xhigh') WHERE id=?1",[mutable])?;
        Ok(())
    }).unwrap();

    f.service.features_set(&f.admin, command("role-defaults",json!({"scope":"machine",
        "ultra_default_tiers":{"main":"high","lead":"med","one_shot":"high","resident":"med","review":"high"}
    }))).await.unwrap();
    f.service.registry.register(ProviderEntry {
        id: "other".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["different".into()],
        has_key: true,
        provider: Some(provider),
    });
    f.service
        .tier_set(
            &f.admin,
            command(
                "new-low",
                json!({"scope":"machine","tier":"low",
        "primary":{"provider_id":"other","model_id":"different","default_thinking":"high"}}),
            ),
        )
        .await
        .unwrap();

    for (call, tier) in [("same", None), ("overridden", Some("med")), ("inherit-override", None)] {
        let result = admit(call, json!({"resume":first,"tier":tier,"task":"Continue card"})).await;
        assert_eq!(completed(&f, &sid, result).await, first);
    }
    assert_eq!(snapshots(&first), [low.clone(), low, med.clone(), med.clone()]);
    for (args, why) in [
        (json!({"resume":first,"tier":"low","task":"Continue"}), "provider"),
        (json!({"resume":first,"model":"other/different","task":"Continue"}), "provider"),
        (json!({"resume":first,"kind":"lead","task":"Continue"}), "inherits"),
    ] {
        let result = admit("blocked", args).await;
        assert!(result.is_error && result.output.contains(why), "{}", result.output);
    }
    assert_eq!(snapshots(&first).len(), 4, "no rejected override created a job");
    let next = completed(&f, &sid, admit("next", json!({"kind":"one_shot","task":"New default"})).await).await;
    let explicit = completed(
        &f,
        &sid,
        admit("explicit", json!({"kind":"one_shot","tier":"med","task":"Explicit override"})).await,
    )
    .await;
    assert_eq!(snapshots(&next), [high.as_str()]);
    assert_eq!(snapshots(&explicit), [med]);
    let review =
        completed(&f, &sid, admit("old-lens", json!({"perspective":"correctness","task":"Review fixture"})).await)
            .await;
    assert_eq!(snapshots(&review), [high], "legacy Ultra lenses also use the review default");
    assert_eq!(
        f.service.store.read_with(|db| harness_store::team::kind_for_card(db, &review)).unwrap(),
        Some(harness_store::team::TeamKind::Review),
        "a fresh background lens retains identity on resume"
    );
    let denied = admit("review-reroute", json!({"resume":review,"tier":"low","task":"Follow up"})).await;
    assert!(denied.is_error && denied.output.contains("provider"), "{}", denied.output);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_accepted_lead_can_collect_member_report_without_reopening_its_card() {
    let (f, p, sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [root],
            )?;
            Ok(())
        })
        .unwrap();
    f.service.registry.agy_mcp().set_team_access(&sid, true, false, false);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let call = |id: &str, args: Value| {
        runner.dispatch_subagent(CallId::new(id), args, CancellationToken::new(), Some(RunId::new("synthetic-board")))
    };
    p.push_med(tool_call_events(
        "member",
        "subagent",
        json!({"kind":"one_shot","tier":"high","task":"Check contract"}),
    ));
    p.push_med(tool_call_events("verify", "bash", json!({"cmd":"node --version","cwd":"."})));
    p.push_med(vec![ModelEvent::TextDelta { text: "Lead complete".into() }]);
    let release = Arc::new(tokio::sync::Notify::new());
    p.high_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        vec![ModelEvent::TextDelta { text: "SYNTHETIC_LATE_REPORT".into() }],
    ));
    let first = call(
        "start",
        json!({"kind":"lead","task":"Lead fixture","team_card":{"acceptance":{
        "kind":"named_test","command":"node --version","cwd":"."}}}),
    )
    .await;
    assert!(!first.is_error, "{}", first.output);
    let id = first.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
    let wait = |id: String| {
        let registry = f.service.registry.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while registry.subagent_runs.lock().unwrap().contains_key(&id) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let member = ultra_api::wait_for_ultra_card(&f, &id, "one_shot").await;
    p.push_med(vec![ModelEvent::TextDelta { text: "Lead processed the member result".into() }]);
    release.notify_one();
    wait(member).await;
    wait(id.clone()).await;
    let accepted_job = || {
        f.service
            .store
            .read_with(|db| {
                Ok(db.query_row(
                    "SELECT job_id FROM team_cards WHERE child=?1 AND card_state='accepted'",
                    [&id],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap()
    };
    let original = accepted_job();
    p.push_med(tool_call_events("get-member", "subagent", json!({"action":"list"})));
    p.push_med(tool_call_events("new-member", "subagent", json!({"kind":"resident","task":"Should not admit"})));
    p.push_med(vec![ModelEvent::TextDelta { text: "Collected".into() }]);
    let second = call("collect", json!({"resume":id,"task":"Collect member result"})).await;
    assert!(!second.is_error, "{}", second.output);
    wait(id.clone()).await;
    assert_eq!(accepted_job(), original);
    assert_eq!(
        f.service
            .store
            .read_with(|db| Ok(db.query_row(
                "SELECT count(*) FROM session WHERE parent_session_id=?1",
                [&id],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
        1
    );
    let requests = p.take_requests();
    let reports: Vec<_> = requests
        .iter()
        .filter(|r| r.session_id.as_str() == id)
        .flat_map(|r| &r.messages)
        .flat_map(|m| &m.blocks)
        .collect();
    // The member report reaches the lead once (its wake); a later list must not repeat an already-delivered report.
    assert!(
        requests
            .iter()
            .filter(|r| r.session_id.as_str() == id)
            .any(|r| format!("{:?}", r.messages).contains("SYNTHETIC_LATE_REPORT")),
        "member report was delivered to the lead"
    );
    assert!(reports.iter().any(|b| matches!(b,Block::ToolResult{call_id,content,is_error:false,..}
        if call_id.as_str()=="get-member" && !content.contains("SYNTHETIC_LATE_REPORT"))));
    assert!(reports.iter().any(|b| matches!(b,Block::ToolResult{call_id,is_error:true,..}
        if call_id.as_str()=="new-member")));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_failed_member_wake_is_not_acknowledged_and_explicit_resume_retries_same_route() {
    let (f, p, sid) = setup_tiered_fixture("auto_approve").await;
    let late_provider = Arc::new(RecordingSubagentProvider::default());
    f.service.registry.register(ProviderEntry {
        id: "synthetic-late".into(),
        kind: "anthropic".into(),
        base_url: String::new(),
        models: vec!["model-late".into()],
        has_key: true,
        provider: Some(late_provider.clone()),
    });
    f.service
        .tier_set(
            &f.admin,
            command(
                "late-tier",
                json!({"scope":"machine","tier":"xhigh",
        "primary":{"provider_id":"synthetic-late","model_id":"model-late","default_thinking":"off"}}),
            ),
        )
        .await
        .unwrap();
    let root = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [root],
            )?;
            Ok(())
        })
        .unwrap();
    f.service.registry.agy_mcp().set_team_access(&sid, true, false, false);
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();
    let call = |id: &str, args: Value| {
        runner.dispatch_subagent(CallId::new(id), args, CancellationToken::new(), Some(RunId::new("synthetic-board")))
    };
    let wait = |lead: String| {
        let registry = f.service.registry.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                while registry.subagent_runs.lock().unwrap().contains_key(&lead) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("lead settled");
        }
    };
    p.push_med(tool_call_events(
        "member",
        "subagent",
        json!({"kind":"one_shot","tier":"high","task":"Check synthetic build"}),
    ));
    p.push_med(tool_call_events(
        "later-member",
        "subagent",
        json!({"kind":"resident","tier":"xhigh","task":"Check second synthetic build"}),
    ));
    p.push_med(vec![ModelEvent::TextDelta { text: "Initial lead report".into() }]);
    p.push_med_error(ProviderError::Protocol { message: "synthetic wake rejected".into() });
    p.push_high(vec![ModelEvent::TextDelta { text: "SYNTHETIC_RETRY_RECEIPT".into() }]);
    let release = Arc::new(tokio::sync::Notify::new());
    late_provider.low_scripts.lock().unwrap().push_back(ScriptAction::Wait(
        release.clone(),
        vec![ModelEvent::TextDelta { text: "SYNTHETIC_REMAINING_MEMBER".into() }],
    ));
    let first = call("lead", json!({"kind":"lead","task":"Lead fixture"})).await;
    assert!(!first.is_error, "{}", first.output);
    let lead = first.output.rsplit("[subagent_id: ").next().unwrap().trim_end_matches(']').to_owned();
    wait(lead.clone()).await;
    let notice = f
        .service
        .store
        .list_undelivered_job_notifications(Some(&lead))
        .unwrap()
        .into_iter()
        .find(|row| row.kind == "job.subagent")
        .expect("failed wake left the member report undelivered");
    assert!(notice.payload.contains("SYNTHETIC_RETRY_RECEIPT"));
    let only_lead = |r: &&PreparedRequest| r.session_id.as_str() == lead;
    let latest_text = |r: &PreparedRequest| {
        r.messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .unwrap()
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    let first = p.take_requests();
    let failed: Vec<_> = first.iter().filter(only_lead).collect();
    assert_eq!(failed.len(), 4, "the failure must not spin up another automatic retry");
    assert_eq!(failed.iter().map(|r| &r.run_id).collect::<std::collections::HashSet<_>>().len(), 2);
    assert_eq!(latest_text(failed[3]).matches("<task-notification>").count(), 1);
    assert_eq!(latest_text(failed[3]).matches("<result>SYNTHETIC_RETRY_RECEIPT</result>").count(), 1);
    assert_eq!(
        f.service.session_subagents(json!({"session_id":sid,"include_team_board":true})).unwrap()["team_board"]
            ["cards"][0]["card_state"],
        "needs_work"
    );

    p.push_med(vec![ModelEvent::TextDelta { text: "Explicit resume accepted".into() }]);
    p.push_med(vec![ModelEvent::TextDelta { text: "Member report processed on the same route".into() }]);
    p.push_med(vec![ModelEvent::TextDelta { text: "Remaining member processed".into() }]);
    let resumed = call("resume", json!({"resume":lead,"task":"Continue the lead"})).await;
    assert!(!resumed.is_error, "{}", resumed.output);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if f.service.store.get_job_notification(&notice.id).unwrap().unwrap().delivered_at.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("explicit resume processes first report before the other member finishes");
    release.notify_one();
    wait(lead.clone()).await;
    let resumed_calls = p.take_requests();
    let resumed: Vec<_> = resumed_calls.iter().filter(only_lead).collect();
    assert_eq!(resumed.len(), 3, "one explicit resume, the pending report, and the other member from the old actor");
    assert_eq!(resumed.iter().map(|r| &r.run_id).collect::<std::collections::HashSet<_>>().len(), 3);
    let copies = |r: &PreparedRequest| {
        r.messages
            .iter()
            .flat_map(|m| &m.blocks)
            .map(|b| match b {
                Block::Text { text } => text.matches("<result>SYNTHETIC_RETRY_RECEIPT</result>").count(),
                _ => 0,
            })
            .sum::<usize>()
    };
    assert_eq!(copies(resumed[0]), 0, "the failed wake must not leak into explicit resume's context");
    assert_eq!(copies(resumed[1]), 1, "the retry appends the durable notice once");
    assert_eq!(latest_text(resumed[2]).matches("<result>SYNTHETIC_REMAINING_MEMBER</result>").count(), 1);
    assert_eq!(latest_text(resumed[1]).matches("<result>SYNTHETIC_RETRY_RECEIPT</result>").count(), 1);
    assert_eq!(
        (resumed[1].provider_id.as_str(), resumed[1].model_id.as_str(), resumed[1].tier),
        ("tiered", "model-med", Tier::Med)
    );
    assert!(f.service.store.get_job_notification(&notice.id).unwrap().unwrap().delivered_at.is_some());
}
