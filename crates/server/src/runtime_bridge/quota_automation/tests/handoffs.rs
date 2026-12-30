//! The handoff of a persistent session to another subscription account.

use super::*;

#[harness_fixture_test::test]
async fn persistent_quota_boundary_does_not_scan_event_history() {
    let f = Fixture::new();
    let plan = f
        .service
        .store
        .read_with(|db| {
            let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {}", persistent::READY))?;
            let rows =
                stmt.query_map(("gpt:test", MODEL, 0_i64, None::<&str>, None::<&str>), |row| row.get::<_, String>(3))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    for alias in ["e", "first"] {
        assert!(plan.iter().any(|step| step.starts_with(&format!("SEARCH {alias} "))), "{plan:#?}");
    }
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn persistent_wrap_needs_a_real_handoff_not_just_an_available_alternate() {
    let f = Fixture::new();
    let rt = &f.service;
    let registry = &rt.registry;
    let model = harness_providers::chatgpt::persistent::MODEL;
    registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: "".into(),
        models: vec![model.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    registry.chatgpt.set_test_account("active");
    let account = current_account(registry, "chatgpt", model).unwrap();
    let sid = f.create();
    let now = auth::now_ms();
    let reset = now + 600_000;
    let target = Target { sid: sid.clone(), account: account.clone(), provider: "chatgpt".into(), model: model.into() };
    record_notice(rt, &target, Window { period: Period::FiveHour, used: 90.0, reset }, now, false).unwrap();
    let wrap = json!({"kind":"quota.wrap","provider_id":"chatgpt","model_id":model,"quota_account":account,"reset_at_ms":reset});
    let paused = |thinking| {
        quota_pause_confirmed(registry, &sid, "run", &pause_target("chatgpt", model, thinking), Some(&wrap)).unwrap()
    };
    assert!(paused(ThinkingLevel::Max));
    registry.chatgpt.set_test_quota_alternate(true);
    assert!(!paused(ThinkingLevel::Max));
    assert!(paused(ThinkingLevel::Persistent));
    registry.chatgpt.set_test_account("switched");
    assert!(!paused(ThinkingLevel::Persistent));
    f.shutdown().await;
}

fn persistent_session(f: &Fixture, id: &str) -> String {
    let model = harness_providers::chatgpt::persistent::MODEL;
    f.service.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: "".into(),
        models: vec![model.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    f.service
        .session_create(
            &f.admin,
            command(
                id,
                json!({
                    "workspace_id":"isolated", "explicit_model":format!("chatgpt/{model}"), "thinking":"persistent",
                    "features_override":{"enable_prefetch":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn start_pinned(f: &Fixture, sid: &str, name: &str) -> (String, Arc<tokio::sync::Notify>) {
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "checkpoint".into() }]);
    send(f, &f.service, sid, name).await;
    let run = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(request) = f.model.requests.lock().unwrap().iter().find(|r| r.session_id.as_str() == sid) {
                assert_eq!(request.thinking, ThinkingLevel::Persistent);
                break request.run_id.as_str().to_owned();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.service.registry.chatgpt.pin_test_persistent_run(&run);
    (run, gate)
}

#[harness_fixture_test::test]
async fn persistent_quota_unknown_429_backs_off_once_per_deadline() {
    let f = Fixture::new();
    let rt = &f.service;
    rt.registry.chatgpt.set_test_account("source");
    let sid = persistent_session(&f, "unknown-reset");
    let (run, gate) = start_pinned(&f, &sid, "compute").await;
    let reject = || {
        schedule_rejection(
            &rt.registry,
            &sid,
            &run,
            &ProviderError::RateLimited {
                message: format!("HTTP 429 {}", json!({"quota_exhausted":true})),
                retry_after_ms: None,
            },
        )
        .unwrap()
    };
    let now = auth::now_ms();
    assert!(reject());
    let first = wait_reset(&rt.store, &sid).unwrap();
    assert!((now + 300_000..=auth::now_ms() + 300_000).contains(&first));
    assert!(reject());
    assert_eq!(wait_reset(&rt.store, &sid), Some(first));
    rt.store
        .write_with(|tx, _| {
            tx.execute(
                "UPDATE meta SET value_json=json_set(value_json,'$.until',0) WHERE key GLOB 'quota_backoff:*'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let retry = auth::now_ms();
    assert!(reject());
    assert!((retry + 600_000..=auth::now_ms() + 600_000).contains(&wait_reset(&rt.store, &sid).unwrap()));
    gate.notify_one();
    finished(&f, &sid, 1).await;
}

#[harness_fixture_test::test]
async fn persistent_quota_handoff_rejection_reserves_once_then_wakes_fresh_native_turn_after_restart() {
    let f = Fixture::new();
    let rt = &f.service;
    let reg = rt.registry.clone();
    reg.chatgpt.set_test_account("source");
    reg.chatgpt.set_test_quota_alternate(true);
    let sid = persistent_session(&f, "native-root");
    let now = auth::now_ms();
    let reset = now + 500_000;
    *f.model.failure_after_script.lock().unwrap() = Some(ProviderError::RateLimited {
        message: format!("HTTP 429 {}", json!({"quota_exhausted":true,"reset_at_ms":reset})),
        retry_after_ms: Some(500_000),
    });
    let (old, gate) = start_pinned(&f, &sid, "continue-work").await;
    assert!(rt.persistent_boundary(now).unwrap().is_none());
    gate.notify_one();
    assert_eq!(finished(&f, &sid, 1).await[0]["status"], "failed");
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    let boundary = rt.persistent_boundary(now).unwrap().expect("confirmed terminal wait");
    let key = blake3::hash(b"other").to_hex().to_string();
    assert!(!rt.commit_persistent_handoff(boundary.clone(), key.clone(), || false).unwrap());
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    assert!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert!(rt
        .commit_persistent_handoff(boundary.clone(), key.clone(), move || {
            reg.chatgpt.set_test_account("other");
            true
        })
        .unwrap());
    assert!(!rt.commit_persistent_handoff(boundary, key, || panic!("duplicate rotation")).unwrap());
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset), "wait survives until durable input admission");
    assert_eq!(f.model.started_requests.lock().unwrap().len(), 1);
    rt.shutdown().await;
    let rt2 = f.restart();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "continued".into() }]);
    rt2.quota_tick(auth::now_ms()).unwrap();
    assert_eq!(finished(&f, &sid, 2).await[1]["status"], "succeeded");
    rt2.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(wait_reset(&rt2.store, &sid), None);
    let cards = notices(&f, &sid, "quota.resume");
    assert_eq!(cards.len(), 1);
    assert!(cards[0]["notification"]["summary"]
        .as_str()
        .unwrap()
        .contains("in a new persistent (∞) turn of GPT-6.3 Astra"));
    {
        let reqs = f.model.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].session_id.as_str(), sid);
        assert_ne!(reqs[1].run_id.as_str(), old);
        assert_eq!(reqs[1].thinking, ThinkingLevel::Persistent);
        assert_eq!(reqs[1].model_id, harness_providers::chatgpt::persistent::MODEL);
        let prompt = serde_json::to_string(&reqs[1].messages).unwrap();
        assert!(prompt.contains("Do not repeat an action that ran"));
        assert!(prompt.contains("continue-work"));
    }
    assert!(f.events(&sid, "cache.keepalive").is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn persistent_quota_tick_does_not_transfer_another_sessions_reading_after_a_manual_switch() {
    let f = Fixture::new();
    let rt = &f.service;
    let chat = &rt.registry.chatgpt;
    chat.set_test_account("source");
    let sid = persistent_session(&f, "first");
    let (old, gate) = start_pinned(&f, &sid, "compute").await;
    let owner = chat.current_account_key().unwrap();
    chat.set_test_account("other");
    let other_sid = persistent_session(&f, "second");
    let (_, other_gate) = start_pinned(&f, &other_sid, "other-compute").await;
    let now = auth::now_ms();
    let reset = (now / 1000 + 600) * 1000;
    chat.test_quota().lock().unwrap().observe_usage(
        &json!({"rate_limit":{
            "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":reset/1000}
        }}),
        now,
    );
    rt.quota_tick(now).unwrap();
    assert!(f.events(&sid, "provider.warning").is_empty());
    assert_eq!(wait_reset(&rt.store, &sid), None);
    assert_eq!(f.events(&other_sid, "provider.warning").len(), 1);
    assert_eq!(wait_reset(&rt.store, &other_sid), Some(reset));
    let wrap: String = rt
        .store
        .read_with(|db| {
            Ok(db.query_row(
        "SELECT json_extract(payload,'$.summary') FROM job_notification WHERE session_id=?1 AND kind='quota.wrap'",
        [&other_sid], |r| r.get(0))?)
        })
        .unwrap();
    assert!(wrap.contains("wait for the reset"));
    assert!(!wrap.contains(persistent::SWITCH_NOTICE));
    assert!(schedule_rejection(
        &rt.registry,
        &sid,
        &old,
        &ProviderError::RateLimited {
            message: format!("HTTP 429 {}", json!({"quota_exhausted":true,"reset_at_ms":reset})),
            retry_after_ms: Some(600_000),
        }
    )
    .unwrap());
    assert_eq!(
        rt.store
            .read_with(|db| Ok(
                db.query_row("SELECT account FROM quota_wait WHERE session_id=?1", [&sid], |r| r.get::<_, String>(0))?
            ))
            .unwrap(),
        format!("gpt:{owner}")
    );
    assert!(rt.persistent_boundary(now).unwrap().is_none());
    gate.notify_one();
    other_gate.notify_one();
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn persistent_quota_wrap_holds_background_receipts_until_switch_resume() {
    let f = Fixture::new();
    let rt = &f.service;
    let reg = rt.registry.clone();
    reg.chatgpt.set_test_account("source");
    reg.chatgpt.set_test_quota_alternate(true);
    let sid = persistent_session(&f, "native-wrap");
    let (_, gate) = start_pinned(&f, &sid, "continue-long-work").await;
    let now = auth::now_ms();
    let reset = (now / 1000 + 600) * 1000;
    reg.chatgpt.test_quota().lock().unwrap().observe_usage(
        &json!({"rate_limit":{
            "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":reset/1000}
        }}),
        now,
    );
    *f.model.pause_after_first.lock().unwrap() = None;
    f.model
        .scripts
        .lock()
        .unwrap()
        .extend(["saved-pause", "continuation"].map(|s| vec![ModelEvent::TextDelta { text: s.to_owned() }]));
    let account = gpt_account(&rt.registry).unwrap();
    rt.quota_tick_with_switch(now, Some(&account)).unwrap();
    f.until("the quota notice", || !notices(&f, &sid, "quota.wrap").is_empty()).await;
    gate.notify_one();
    let runs = finished(&f, &sid, 2).await;
    // The paused original and the wrap turn can record run.finished in either order.
    assert!(runs.iter().any(|r| r["status"] == "succeeded" && r["reason"] == "quota_paused"), "{runs:?}");
    let wrap_run = f.model.requests.lock().unwrap()[1].run_id.as_str().to_string();
    reg.chatgpt.pin_test_persistent_run(&wrap_run);
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    assert_eq!(notices(&f, &sid, "quota.wrap")[0]["notification"]["summary"], persistent::SWITCH_NOTICE);
    assert!(rt.persistent_boundary(now).unwrap().is_some());
    // An older switch's quota.resume that already opened its turn (and failed, so it was
    // never acknowledged) is spent. It must not hold every later wrap forever.
    let stale = json!({"job_id":"quota.resume:old","job_kind":"quota.resume","quota_account":"gpt:other"});
    rt.store.enqueue_job_notification("quota.resume:old", &sid, "quota.resume", &stale.to_string(), 1).unwrap();
    assert!(rt.persistent_boundary(now).unwrap().is_none(), "an unconsumed resume still holds the switch");
    // Mark the session's first turn as the one that consumed the old resume.
    let owner = sid.clone();
    let original: String = rt
        .store
        .write_with(move |tx, _| {
            let (seq, payload): (i64, String) = tx.query_row(
                "SELECT seq,payload_json FROM event
            WHERE stream_id=?1 AND type='run.started' ORDER BY seq LIMIT 1",
                [&owner],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            tx.execute(
                "UPDATE event SET payload_json=json_insert(payload_json,'$.input_ids[#]','jinp_quota.resume:old')
            WHERE stream_id=?1 AND seq=?2",
                (&owner, seq),
            )?;
            Ok(payload)
        })
        .unwrap();
    assert!(rt.persistent_boundary(now).unwrap().is_some(), "a consumed resume does not block the next switch");
    let owner = sid.clone();
    rt.store
        .write_with(move |tx, _| {
            let seq: i64 = tx.query_row(
                "SELECT seq FROM event WHERE stream_id=?1 AND type='run.started'
            ORDER BY seq LIMIT 1",
                [&owner],
                |r| r.get(0),
            )?;
            tx.execute("UPDATE event SET payload_json=?3 WHERE stream_id=?1 AND seq=?2", (&owner, seq, &original))?;
            tx.execute("DELETE FROM job_notification WHERE session_id=?1 AND id='quota.resume:old'", [&owner])?;
            Ok(())
        })
        .unwrap();
    let row = json!({"job_id":"finished-daemon","job_kind":"daemon","summary":"daemon complete","status":"succeeded"});
    rt.store.enqueue_job_notification("receipt", &sid, "daemon", &row.to_string(), auth::now_ms()).unwrap();

    let row = json!({"job_id":"finished-job","job_kind":"job.bridge","summary":"result ready","status":"succeeded"});
    rt.store.enqueue_job_notification("receipt-2", &sid, "job.bridge", &row.to_string(), auth::now_ms()).unwrap();
    let (mut rounds, prior) = {
        let sessions = rt.sessions.lock().unwrap();
        let state = &sessions[&sid];
        let mut rounds = state._job_notifications.rounds.clone();
        let prior = *rounds.borrow_and_update();
        state.session_tool_runner.jobs.wake_notifications();
        (rounds, prior)
    };
    tokio::time::timeout(Duration::from_secs(30), rounds.wait_for(|n| *n > prior)).await.unwrap().unwrap();
    assert_eq!(f.events(&sid, "run.started").len(), 2, "receipts cannot open a turn on the old account");
    assert_eq!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 2);
    assert!(rt.persistent_boundary(now).unwrap().is_some(), "receipts do not steal the cutoff");
    // The shared admission check is also called by the actor for work that
    // entered its pending queue just before the quota wait was inserted.
    assert!(!rt
        .store
        .read_with(|db| harness_store::job_notifications::job_wake_allowed(
            db,
            &sid,
            &["receipt".into()],
            Some((&account.to_string(), "chatgpt", harness_providers::chatgpt::persistent::MODEL)),
            false,
            now,
        ))
        .unwrap());
    // Mirror the real sequence: the quota wrap succeeds, then the ordinary
    // skeletal handoff advances the session epoch and seals a new checkpoint.
    let event_seq =
        commit_event(&rt.dispatcher, &sid, "context.activated", None, json!({"reason":"skeletal_handoff"}), None, now)
            .unwrap();
    let owner = sid.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO checkpoint(id,session_id,through_seq,through_gseq,epoch_no,
            context_spec_hash,context_hash,file_change_cut,created_at_ms)
            SELECT 'quota-fixture-handoff',s.id,e.seq,e.gseq,s.epoch_no+1,
            c.context_spec_hash,c.context_hash,c.file_change_cut,?3
            FROM session s JOIN checkpoint c ON c.id=s.active_checkpoint_id
            JOIN event e ON e.stream_id=s.id AND e.seq=?2 WHERE s.id=?1",
                (&owner, event_seq as i64, now),
            )?;
            tx.execute(
                "UPDATE session SET epoch_no=epoch_no+1,active_checkpoint_id='quota-fixture-handoff'
            WHERE id=?1",
                [&owner],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(rt.persistent_boundary(now).unwrap().is_some(), "skeletal handoff preserves the source");
    let owner = sid.clone();
    for (reason, expected) in [("rewind_squash", false), ("skeletal_handoff", true)] {
        let owner = owner.clone();
        rt.store
            .write_with(move |tx, _| {
                tx.execute(
                    "UPDATE event SET payload_json=json_set(payload_json,'$.reason',?3)
                WHERE stream_id=?1 AND seq=?2",
                    (&owner, event_seq as i64, reason),
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(rt.persistent_boundary(now).unwrap().is_some(), expected);
    }
    // Restore the fixture actor's unchanged epoch; the durable cross-window
    // boundary has already been asserted above against the changed checkpoint.
    let owner = sid.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET epoch_no=epoch_no-1,
            active_checkpoint_id=(SELECT id FROM checkpoint WHERE session_id=?1
                AND id<>'quota-fixture-handoff' ORDER BY through_seq DESC LIMIT 1)
            WHERE id=?1",
                [&owner],
            )?;
            Ok(())
        })
        .unwrap();
    let boundary = rt.persistent_boundary(now).unwrap().expect("receipt-only turn must not replace pause");
    let key = blake3::hash(b"other").to_hex().to_string();
    assert!(rt
        .commit_persistent_handoff(boundary, key, move || {
            reg.chatgpt.set_test_account("other");
            true
        })
        .unwrap());
    rt.quota_deliver_due(now).unwrap();
    assert_eq!(finished(&f, &sid, 3).await[2]["status"], "succeeded");
    assert_eq!(f.events(&sid, "run.started").len(), 3);
    let wake = notices(&f, &sid, "quota.resume");
    let jobs = wake[0]["notification"]["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs.iter().filter(|j| j["job_id"] == "finished-daemon").count(), 1);
    assert_eq!(jobs.iter().filter(|j| j["job_id"] == "finished-job").count(), 1);
    assert!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert_eq!(wait_reset(&rt.store, &sid), None);
    assert_eq!(notices(&f, &sid, "quota.resume")[0]["notification"]["persistent_handoff"]["source_run"], wrap_run);
    assert_eq!(notices(&f, &sid, "quota.resume").len(), 1);
    assert!(f.model.requests.lock().unwrap().iter().all(|r| r.thinking == ThinkingLevel::Persistent));
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn persistent_quota_only_an_acknowledged_ultra_root_wrap_allows_the_boundary() {
    let f = Fixture::new();
    let rt = &f.service;
    let reg = rt.registry.clone();
    reg.chatgpt.set_test_account("source");
    reg.chatgpt.set_test_quota_alternate(true);
    let sid = persistent_session(&f, "native-ultra");
    let owner = sid.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                [&owner],
            )?;
            Ok(())
        })
        .unwrap();
    let (_, gate) = start_pinned(&f, &sid, "ultra-work").await;
    let now = auth::now_ms();
    let reset = (now / 1000 + 600) * 1000;
    reg.chatgpt.test_quota().lock().unwrap().observe_usage(
        &json!({"rate_limit":{
            "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":reset/1000}
        }}),
        now,
    );
    rt.quota_tick(now).unwrap();
    let owner = sid.clone();
    let through = rt.store.read_with(|db| harness_store::team::offer_window(db, &sid)).unwrap().unwrap().through;
    assert!(rt.persistent_boundary(now).unwrap().is_none());
    rt.store.write_with(move |tx, _| harness_store::team::advance(tx, &owner, through)).unwrap();
    gate.notify_one();
    let turns = finished(&f, &sid, 1).await;
    assert_eq!(turns[0]["reason"], "quota_paused", "{turns:?}");
    assert!(notices(&f, &sid, "quota.wrap").is_empty());
    let boundary = rt.persistent_boundary(now).unwrap().expect("acknowledged Ultra pause");
    let owner = sid.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute("UPDATE session SET current_thinking='max' WHERE id=?1", [&owner])?;
            Ok(())
        })
        .unwrap();
    assert!(!rt.commit_persistent_handoff(boundary, "other".into(), || panic!("changed choice")).unwrap());
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    f.shutdown().await;
}

/// Persistent run bound to an account with little or no quota left; returns (quota_notice rows, wait reset) after one tick.
async fn credits_persistent_tick(
    used: u8,
    fallback: bool,
    credits: bool,
    alternate: bool,
    switch: bool,
) -> (i64, Option<i64>) {
    let f = Fixture::new();
    let rt = &f.service;
    let reg = rt.registry.clone();
    reg.chatgpt.set_test_account("source");
    reg.chatgpt.set_test_quota_alternate(alternate);
    if fallback {
        rt.quota_automation_set(&f.admin, json!({"config":{"credits_fallback":true}})).unwrap();
    }
    let sid = persistent_session(&f, "native-credits");
    let (_, gate) = start_pinned(&f, &sid, "continue-long-work").await;
    let now = auth::now_ms();
    let reset = (now / 1000 + 600) * 1000;
    reg.chatgpt.test_quota().lock().unwrap().observe_usage(
        &json!({
            "credits":{"has_credits":credits,"unlimited":false,"balance":"5"},
            "rate_limit":{"primary_window":{"used_percent":used,"limit_window_seconds":18000,"reset_at":reset/1000}}
        }),
        now,
    );
    let account = gpt_account(&rt.registry).unwrap();
    rt.quota_tick_with_switch(now, switch.then_some(&account)).unwrap();
    let owner = sid.clone();
    let rows = rt
        .store
        .read_with(|db| {
            Ok(db
                .query_row("SELECT count(*) FROM quota_notice WHERE session_id=?1", [&owner], |r| r.get::<_, i64>(0))?)
        })
        .unwrap();
    let wait = wait_reset(&rt.store, &sid);
    gate.notify_one();
    f.shutdown().await;
    (rows, wait)
}

#[harness_fixture_test::test]
async fn persistent_run_with_credits_stays_until_a_subscription_has_quota() {
    // At the threshold, before any credit is used, and when the quota is used up.
    for used in [91, 100] {
        let tick =
            |fallback, credits, alternate, switch| credits_persistent_tick(used, fallback, credits, alternate, switch);
        assert_eq!(tick(false, true, false, false).await.0, 1, "{used}: without the switch, credits change nothing");
        assert_eq!(tick(true, false, false, false).await.0, 1, "{used}: without credits the run stops");
        assert_eq!(tick(true, true, false, false).await, (0, None), "{used}: the run goes on with credits");
        assert_eq!(tick(true, true, true, false).await, (0, None), "{used}: the other account has too little quota");
        let (rows, wait) = tick(true, true, true, true).await;
        assert_eq!(rows, 1, "{used}: the run moves to a subscription account");
        assert!(wait.is_some());
    }
}
