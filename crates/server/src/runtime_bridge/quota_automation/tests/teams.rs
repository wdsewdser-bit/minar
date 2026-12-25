//! Quota notices and wakes of sessions with subagents and teams.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_child_is_wrapped_held_warm_and_named_in_the_parent_wake() {
    check_running_child_quota_wake(false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_team_recovery_includes_paused_ordinary_child_after_ultra_is_off() {
    check_running_child_quota_wake(true).await;
}

async fn check_running_child_quota_wake(with_team_history: bool) {
    let (f, sid, _, reset, _) = fixture().await;
    let rt = &f.service;
    let child = format!("{sid}-subagent-quota");
    let (parent, id) = (sid.clone(), child.clone());
    rt.store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO stream (id,kind,last_seq) VALUES (?1,'session',0)", [&id])?;
            tx.execute("INSERT INTO session (id,workspace_id,title,baseline_tier,active_tier,backend_id,model_id,
                    features_json,policy_json,settings_json,current_thinking,state,created_at_ms,updated_at_ms,parent_session_id)
                SELECT ?1,workspace_id,'child',baseline_tier,active_tier,backend_id,model_id,features_json,policy_json,
                    '{\"subagent_name\":\"scan\"}',current_thinking,'idle',created_at_ms,updated_at_ms,id FROM session WHERE id=?2", [&id, &parent])?;
            Ok(())
        })
        .unwrap();
    if with_team_history {
        assert!(!team::root_is_ultra(&rt.store, &sid).unwrap());
        fixture_lead(&f, &sid, "old-lead", false);
        fixture_lead(&f, &sid, "completed-team-once", false);
        let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
        rt.store
            .write_with(move |tx, _| {
                tx.execute(
                    "UPDATE job SET state='succeeded' WHERE id IN ('job-old-lead','job-completed-team-once')",
                    [],
                )?;
                tx.execute("UPDATE team_card SET kind='one_shot' WHERE child='completed-team-once'", [])?;
                tx.execute(
                    "INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
                VALUES ('completed-team-once',?1,'five_hour',?2)",
                    (&account, reset),
                )?;
                Ok(())
            })
            .unwrap();
    }
    rt.registry.subagent_runs.lock().unwrap().insert(
        child.clone(),
        subagent_background::LiveRun {
            hot: None,
            parent: sid.clone(),
            cancel: Default::default(),
            done: Default::default(),
            dispatch_seq: None,
            readonly: true,
            started_ms: 0,
        },
    );
    rt.registry.cache_keepalive.child_parents.lock().unwrap().insert(child.clone(), sid.clone());
    let request = PreparedRequest {
        session_id: SessionId::new(&child),
        run_id: RunId::new(&child),
        step_id: StepId::new("subagent-last"),
        provider_id: ProviderId::new(PROVIDER),
        model_id: MODEL.into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: QuotaBucketId::new("subagent"),
        system_layers: Vec::new(),
        messages: Vec::new(),
        tools_schema: json!([]),
        max_output_tokens: 16,
    };
    rt.registry.child_cache_start(request.clone());
    assert!(!rt.registry.child_quota_held(&child));
    send(&f, rt, &sid, "cross").await;
    finished(&f, &sid, 1).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    // No turn runs behind this entry, so the parent learns that the child could not be told.
    until("the parent hears about the child", || !child_notices(&f, &sid).is_empty()).await;
    assert_eq!(child_notices(&f, &sid)[0]["state"], "not_reached");
    finished(&f, &sid, 3).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    assert!(rt.store.list_undelivered_job_notifications(Some(&child)).unwrap().is_empty());
    assert!(rt.registry.child_quota_held(&child));
    rt.registry.subagent_runs.lock().unwrap().remove(&child);
    rt.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    // The parent's wait is spent, yet the child's own record still covers the grace period.
    assert!(rt.registry.keeper_quota_wake(&request).is_some());
    finished(&f, &sid, 4).await;
    let wake = notices(&f, &sid, "quota.resume");
    assert_eq!(wake.len(), 1);
    let summary = wake[0]["notification"]["summary"].as_str().unwrap();
    assert!(
        summary.contains("These subagents wrapped up for the quota: scan") && summary.contains("resume"),
        "{summary}"
    );
    assert!(!summary.contains("old-lead") && !summary.contains("completed-team-once"), "{summary}");
    assert!(f.events(&child, "run.started").is_empty());
}

#[harness_fixture_test::test]
async fn a_member_that_asks_waits_for_its_answer_and_not_for_the_quota() {
    let (f, root, _, reset, _) = fixture().await;
    let rt = &f.service;
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    fixture_lead(&f, &root, "member", false);
    for (status, waits) in [("paused", Some(reset)), ("waiting", None)] {
        let account = account.clone();
        rt.store
            .write_with(move |tx, _| {
                tx.execute(WAIT, ("member", account, PROVIDER, MODEL, reset, false))?;
                Ok(())
            })
            .unwrap();
        team::settle(&rt.store, "member", status).unwrap();
        assert_eq!(wait_reset(&rt.store, "member"), waits, "{status}");
    }
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_due_card_can_start_an_idle_api_lead_but_not_a_private_native_lead() {
    let (f, root, _, reset, _) = fixture().await;
    let rt = &f.service;
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    for (sid, native) in [("api-lead", false), ("native-lead", true)] {
        fixture_lead(&f, &root, sid, native);
        let a = account.clone();
        rt.store
            .write_with(move |tx, _| {
                tx.execute(WAIT, (sid, a, PROVIDER, MODEL, reset, false))?;
                Ok(())
            })
            .unwrap();
        // Force the legacy enqueue implementation; the current team path
        // deliberately never issues these child-directed notifications.
        release_due(
            &rt.store,
            &Target { sid: sid.into(), account: account.clone(), provider: PROVIDER.into(), model: MODEL.into() },
            reset,
            reset,
        )
        .unwrap();
    }
    rt.quota_deliver_due(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(finished(&f, "api-lead", 1).await[0]["status"], "succeeded");
    assert_eq!(notices(&f, "api-lead", "quota.resume").len(), 1);
    assert!(f.events("native-lead", "run.started").is_empty());
    assert!(rt.ensure_session("native-lead").is_err());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_quota_retry_after_root_429_retains_cross_account_branch() {
    check_quota_retry_after_root_429(false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_off_while_root_retries_429_retains_cross_account_branch() {
    check_quota_retry_after_root_429(true).await;
}

async fn check_quota_retry_after_root_429(turn_off_before_reset: bool) {
    let (f, root, _, reset, next_reset) = fixture().await;
    let rt = &f.service;
    rt.registry.chatgpt.set_test_account("retry-member-account");
    rt.registry.register(ProviderEntry {
        id: "fixture-retry-gpt".into(),
        kind: "gpt".into(),
        base_url: "".into(),
        models: vec!["member".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let account = current_account(&rt.registry, "fixture-retry-gpt", "member").unwrap();
    fixture_lead(&f, &root, "retry-lead", false);
    fixture_lead(&f, &root, "completed-once", false);
    let sid = root.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [&sid],
            )?;
            tx.execute("UPDATE team_card SET kind='one_shot' WHERE child='completed-once'", [])?;
            tx.execute("UPDATE job SET state='succeeded' WHERE id='job-completed-once'", [])?;
            for child in ["retry-lead", "completed-once"] {
                tx.execute(WAIT, (child, &account, "fixture-retry-gpt", "member", reset, true))?;
            }
            Ok(())
        })
        .unwrap();
    send(&f, rt, &root, "arm-resume-rejection").await;
    assert_eq!(finished(&f, &root, 1).await[0]["status"], "succeeded");
    rt.quota_deliver_due(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(finished(&f, &root, 2).await[1]["status"], "failed");
    assert_eq!(wait_reset(&rt.store, &root), Some(next_reset));
    if turn_off_before_reset {
        turn_ultra_off(&f, &root).await;
    }
    rt.quota_tick(next_reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(team::root_is_ultra(&rt.store, &root).unwrap(), !turn_off_before_reset);
    assert_eq!(finished(&f, &root, 3).await[2]["status"], "succeeded");
    let wakes = notices(&f, &root, "quota.resume");
    assert_eq!(wakes.len(), 2);
    assert!(wakes.iter().all(|e| e["notification"]["summary"].as_str().unwrap().contains("retry-lead")), "{wakes:?}");
    assert!(wakes.iter().all(|e| !e["notification"]["summary"].as_str().unwrap().contains("completed-once")));
    assert!(wait_reset(&rt.store, "completed-once").is_none());
    assert!(f.events("completed-once", "run.started").is_empty());
    assert!(!rt.sessions.lock().unwrap().contains_key("completed-once"));
    assert!(rt.store.list_undelivered_job_notifications(Some("completed-once")).unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_off_before_shared_reset_releases_one_complete_team_summary() {
    let (f, root, _, reset, _) = fixture().await;
    let rt = &f.service;
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    fixture_lead(&f, &root, "shared-reset-lead", false);
    let sid = root.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [&sid],
            )?;
            // A hard 429 wait need not have an earlier five-hour threshold notice.
            for waiting in [sid.as_str(), "shared-reset-lead"] {
                tx.execute(WAIT, (waiting, &account, PROVIDER, MODEL, reset, true))?;
            }
            Ok(())
        })
        .unwrap();
    turn_ultra_off(&f, &root).await;
    rt.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert!(!team::root_is_ultra(&rt.store, &root).unwrap());
    assert_eq!(finished(&f, &root, 1).await[0]["status"], "succeeded");
    let wakes = notices(&f, &root, "quota.resume");
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0]["notification"]["summary"].as_str().unwrap().contains("shared-reset-lead"), "{wakes:?}");
    assert!(wait_reset(&rt.store, &root).is_none());
    assert!(wait_reset(&rt.store, "shared-reset-lead").is_none());
    assert!(f.events("shared-reset-lead", "run.started").is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_team_warning_keeps_model_details_out_of_the_banner() {
    let (f, root, _, reset, _) = fixture().await;
    let rt = &f.service;
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    let lead = "banner-lead";
    fixture_lead(&f, &root, lead, false);
    rt.store
        .write_with(move |tx, _| {
            tx.execute("UPDATE job SET state='running' WHERE id='job-banner-lead'", [])?;
            Ok(())
        })
        .unwrap();
    team::tick(
        rt,
        &HashMap::from([(account, vec![Window { period: Period::Week, used: 90.0, reset }])]),
        auth::now_ms(),
    )
    .unwrap();
    for (sid, banner) in [
        (lead, "Subscription: weekly quota 90.0% used."),
        (root.as_str(), "Subscription: a direct branch: weekly quota 90.0% used."),
    ] {
        let warnings = f.events(sid, "provider.warning");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["code"], "QUOTA_HIGH");
        assert_eq!(warnings[0]["quota_bucket_id"], "claude:weekly");
        assert_eq!(warnings[0]["message"], banner);
        assert_eq!(warnings[0]["reset_at_ms"], reset);
        let inbox = rt.store.read_with(|db| harness_store::team::offer_window(db, sid)).unwrap().unwrap().text;
        assert!(inbox.contains("when this notice was made"), "{inbox}");
        assert!(inbox.contains(&harness_types::clock::utc_iso(reset)), "{inbox}");
    }
}

#[harness_fixture_test::test]
async fn ultra_wrap_requires_own_acknowledged_inbox_item_and_same_run() {
    let (f, sid, _, reset, _) = fixture().await;
    let rt = &f.service;
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    let owner = sid.clone();
    rt.store.write_with(move |tx,_| {
        tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
            VALUES ('fixture-active',?1,1,'low',?2,?3,'low','running','{}','{}',0)", (owner,PROVIDER,MODEL))?;
        Ok(())
    }).unwrap();
    let t = Target { sid: sid.clone(), account, provider: PROVIDER.into(), model: MODEL.into() };
    let target = pause_target(PROVIDER, MODEL, ThinkingLevel::Low);
    let paused = |run| quota_pause_confirmed(&rt.registry, &sid, run, &target, None).unwrap();
    team::root_notice(rt, &t, Window { period: Period::FiveHour, used: 90.0, reset }, auth::now_ms(), false).unwrap();
    assert!(!paused("fixture-active"));
    let owner = sid.clone();
    let through = rt.store.read_with(|db| harness_store::team::offer_window(db, &sid)).unwrap().unwrap().through;
    rt.store.write_with(move |tx, _| harness_store::team::advance(tx, &owner, through)).unwrap();
    assert!(paused("fixture-active"));
    assert!(!paused("other"));
    f.shutdown().await;
}
