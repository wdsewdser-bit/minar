//! A turn refused for its quota, the wait for the reset, and the wake after it.

use super::*;

#[test]
fn quota_weekly_and_unknown_429_backoff() {
    let t = |s| harness_providers::parse_quota_reset_time(s).unwrap();
    assert_eq!(
        harness_providers::quota_reset_from_message(
            "You've hit your weekly limit · resets Jan 2, 3:30pm (Asia/Shanghai)",
            t("2026-12-31T23:00:00Z")
        ),
        Some(t("2027-01-02T07:30:00Z"))
    );
    assert_eq!(
        [1, 2, 3, 4, 5, 255].map(harness_providers::quota_backoff_ms),
        [300_000, 600_000, 1_200_000, 2_400_000, 3_600_000, 3_600_000]
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hard_quota_rejection_holds_receipts_for_one_main_wake_after_reset() {
    let (f, sid, other, reset, _) = fixture().await;
    let rt = &f.service;
    send(&f, rt, &sid, "reject").await;
    assert_eq!(finished(&f, &sid, 1).await[0]["status"], "failed");
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    assert!(rt
        .store
        .read_with(|c| harness_store::job_notifications::job_wake_allowed(
            c,
            &other,
            &[],
            Some(("different-account", PROVIDER, MODEL)),
            false,
            auth::now_ms()
        ))
        .unwrap());
    assert!(!rt
        .store
        .read_with(|c| harness_store::job_notifications::job_wake_allowed(
            c,
            &other,
            &[],
            Some((&account.to_string(), PROVIDER, MODEL)),
            false,
            auth::now_ms()
        ))
        .unwrap());
    for i in 0..33 {
        let id = format!("quota-result-{i}");
        let kind = if i < 31 { "job.subagent" } else { "job.bridge" };
        let body = json!({"job_id":id,"job_kind":kind,"status":"succeeded","summary":id});
        assert!(rt.store.enqueue_job_notification(&id, &sid, kind, &body.to_string(), auth::now_ms()).unwrap());
    }
    let drain = |id: &str| {
        let sessions = rt.sessions.lock().unwrap();
        let state = &sessions[id];
        let mut rounds = state._job_notifications.rounds.clone();
        let prior = *rounds.borrow_and_update();
        state.session_tool_runner.jobs.wake_notifications();
        async move {
            tokio::time::timeout(Duration::from_secs(30), rounds.wait_for(|n| *n > prior)).await.unwrap().unwrap();
        }
    };
    drain(&sid).await;
    let peer_receipt =
        json!({"job_id":"peer-receipt","job_kind":"daemon","status":"succeeded","summary":"peer result"});
    assert!(rt
        .store
        .enqueue_job_notification("peer-receipt", &other, "daemon", &peer_receipt.to_string(), auth::now_ms())
        .unwrap());
    rt.ensure_session(&other).unwrap();
    drain(&other).await;
    assert!(f.events(&other, "run.started").is_empty());
    assert_eq!(
        wait_reset(&rt.store, &other),
        Some(reset),
        "same account receives a durable recovery rather than stranding its receipts"
    );
    assert_eq!(f.events(&sid, "run.started").len(), 1, "no autonomous turn during cooldown");
    assert_eq!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 33);
    rt.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(finished(&f, &sid, 2).await[1]["status"], "succeeded");
    assert_eq!(f.events(&sid, "run.started").len(), 2);
    let cards = notices(&f, &sid, "quota.resume");
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["notification"]["jobs"].as_array().unwrap().len(), 34);
    assert!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert_eq!(finished(&f, &other, 1).await[0]["status"], "succeeded");
    let peer = notices(&f, &other, "quota.resume");
    assert_eq!(peer.len(), 1);
    assert_eq!(peer[0]["notification"]["jobs"][1]["job_id"], "peer-receipt");
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn peer_cooldown_is_limited_to_the_rejected_model() {
    let (f, sid, other, reset, _) = fixture().await;
    let rt = &f.service;
    send(&f, rt, &sid, "reject").await;
    finished(&f, &sid, 1).await;
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    let allowed = |session: &str, model: &str| {
        rt.store
            .read_with(|c| {
                harness_store::job_notifications::job_wake_allowed(
                    c,
                    session,
                    &[],
                    Some((&account.to_string(), PROVIDER, model)),
                    false,
                    auth::now_ms(),
                )
            })
            .unwrap()
    };
    assert!(allowed(&other, "another-model"));
    assert!(!allowed(&other, MODEL));
    assert!(!allowed(&sid, "another-model"), "a session's own rejection still covers its account");
    assert!(!hold_shared_job_wake(&rt.store, &other, &account.to_string(), PROVIDER, "another-model").unwrap());
    assert_eq!(wait_reset(&rt.store, &other), None);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn successful_retry_before_reset_lifts_the_peer_cooldown() {
    let (f, sid, other, reset, _) = fixture().await;
    let rt = &f.service;
    send(&f, rt, &sid, "reject").await;
    let failed = finished(&f, &sid, 1).await;
    assert_eq!(failed[0]["status"], "failed");
    let account = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    assert!(hold_shared_job_wake(&rt.store, &other, &account.to_string(), PROVIDER, MODEL).unwrap());
    let receipt = json!({"job_id":"held-receipt","job_kind":"daemon","status":"succeeded","summary":"held"});
    assert!(rt
        .store
        .enqueue_job_notification("held-receipt", &other, "daemon", &receipt.to_string(), auth::now_ms())
        .unwrap());
    // A run that began before the rejection proves nothing.
    let old_run = f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
    recover_after_success(&rt.registry, &rt.store, &sid, &old_run).unwrap();
    assert_eq!(wait_reset(&rt.store, &other), Some(reset));

    tokio::time::sleep(Duration::from_millis(5)).await;
    send(&f, rt, &sid, "retry").await;
    assert_eq!(finished(&f, &sid, 2).await[1]["status"], "succeeded");
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset), "the retried session keeps its scheduled wake");
    assert!(rt
        .store
        .read_with(|c| harness_store::job_notifications::job_wake_allowed(
            c,
            &sid,
            &[],
            Some((&account.to_string(), PROVIDER, MODEL)),
            false,
            auth::now_ms()
        ))
        .unwrap());
    assert!(wait_reset(&rt.store, &other).unwrap() < auth::now_ms());
    rt.quota_tick(auth::now_ms()).unwrap();
    assert_eq!(finished(&f, &other, 1).await[0]["status"], "succeeded");
    let wake = notices(&f, &other, "quota.resume");
    assert_eq!(wake.len(), 1);
    assert_eq!(wake[0]["notification"]["jobs"][1]["job_id"], "held-receipt");
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_turn_persists_across_restart_and_obeys_pause_and_deadline() {
    let (f, sid, _, reset, _) = fixture().await;
    send(&f, &f.service, &sid, "reject").await;
    let runs = finished(&f, &sid, 1).await;
    assert_eq!(runs[0]["status"], "failed");
    assert_eq!(
        wait_reset(&f.service.store, &sid),
        Some(reset),
        "{runs:?}; warnings={:?}",
        f.events(&sid, "provider.warning")
    );
    let key = format!("job_wake_paused:{sid}");
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true')", [&key])?;
            Ok(())
        })
        .unwrap();
    f.service.shutdown().await;
    let restarted = f.restart();
    let mut config = harness_store::StoreConfig::new(f._dir.path().join("data"));
    config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    assert_eq!(wait_reset(&Store::open(config).unwrap(), &sid), Some(reset));
    restarted.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(wait_reset(&restarted.store, &sid), Some(reset));
    assert!(restarted.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert!(notices(&f, &sid, "quota.resume").is_empty());
    send(&f, &restarted, &sid, "manual-success").await;
    assert_eq!(finished(&f, &sid, 2).await[1]["status"], "succeeded");
    assert!(!restarted.store.read_with(|c| harness_store::job_notifications::job_wakes_paused(c, &sid)).unwrap());
    restarted.quota_tick(reset + RESUME_SAFETY_MS - 1).unwrap();
    assert_eq!(wait_reset(&restarted.store, &sid), Some(reset));
    restarted.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(finished(&f, &sid, 3).await[2]["status"], "succeeded");
    assert_eq!(wait_reset(&restarted.store, &sid), None);
    let cards = notices(&f, &sid, "quota.resume");
    assert_eq!(cards.len(), 1);
    assert!(cards[0]["notification"]["summary"].as_str().unwrap().contains(RESUME));
    assert!(f.events(&sid, "message.finalized").iter().any(|e| e["text"] == "mock-resumed"));
    restarted.quota_tick(reset + RESUME_SAFETY_MS + 10_000).unwrap();
    assert_eq!(notices(&f, &sid, "quota.resume").len(), 1);
}

#[harness_fixture_test::test]
async fn quota_rejection_after_failed_wake_pause_hands_recovery_to_quota_but_keeps_job_wakes_paused() {
    let (f, sid, _, reset, _) = fixture().await;
    let key = format!("job_wake_paused:{sid}");
    let k2 = key.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,'true')", [&k2])?;
            Ok(())
        })
        .unwrap();
    send(&f, &f.service, &sid, "reject").await;
    assert_eq!(finished(&f, &sid, 1).await[0]["status"], "failed");
    assert_eq!(wait_reset(&f.service.store, &sid), Some(reset));
    // Ordinary job notifications stay held by the pause.
    assert!(f.service.store.read_with(|c| harness_store::job_notifications::job_wakes_paused(c, &sid)).unwrap());
    f.service.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(finished(&f, &sid, 2).await[1]["status"], "succeeded");
    assert_eq!(notices(&f, &sid, "quota.resume").len(), 1);
    assert!(f.service.store.read_with(|c| harness_store::job_notifications::job_wakes_paused(c, &sid)).unwrap());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreign_subscription_recovery_runs_on_receivers_route() {
    let (f, root, other, reset, next_reset) = fixture().await;
    let rt = &f.service;
    rt.registry.chatgpt.set_test_account("ultra-gpt-fixture-identity");
    rt.registry.register(ProviderEntry {
        id: "fixture-gpt".into(),
        kind: "gpt".into(),
        base_url: "".into(),
        models: vec!["member".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let gpt = current_account(&rt.registry, "fixture-gpt", "member").unwrap();
    let claude = current_account(&rt.registry, PROVIDER, MODEL).unwrap();
    assert!(matches!(gpt, QuotaAccount::Gpt(_)) && claude == QuotaAccount::ClaudeSdk);
    assert_ne!(gpt, claude);
    send(&f, rt, &root, "below").await;
    assert_eq!(finished(&f, &root, 1).await[0]["status"], "succeeded");
    let (main, peer) = (root.clone(), other.clone());
    rt.store
        .write_with(move |tx, _| {
            tx.execute(WAIT, (&main, &gpt, "fixture-gpt", "member", reset, false))?;
            tx.execute(WAIT, (&peer, &claude, PROVIDER, MODEL, next_reset, false))?;
            Ok(())
        })
        .unwrap();
    rt.quota_deliver_due(reset + RESUME_SAFETY_MS).unwrap();
    let resumed = finished(&f, &root, 2).await;
    let started = f.events(&root, "run.started");
    assert_eq!(started[1]["backend"], PROVIDER, "{started:?}");
    assert_eq!(resumed[1]["status"], "succeeded", "{resumed:?}; errors={:?}", f.events(&root, "error.recorded"));
    assert_eq!(notices(&f, &root, "quota.resume")[0]["notification"]["provider_id"], "fixture-gpt");
    assert!(f.events(&other, "run.started").is_empty());
    assert_eq!(wait_reset(&rt.store, &other), Some(next_reset));
}

#[test]
fn the_resume_text_names_the_subagents_when_only_they_were_paused() {
    let names = vec!["art12".to_owned()];
    let child_only = wake::resume_summary(false, &names);
    assert!(
        child_only.starts_with("The subagents art12")
            && child_only.contains("This session itself did not stop")
            && child_only.contains("resume"),
        "{child_only}"
    );
    assert!(!child_only.contains("Read the ledger"));
    let own = wake::resume_summary(true, &names);
    assert!(own.starts_with(RESUME) && own.contains("These subagents wrapped up for the quota: art12"));
    assert_eq!(wake::resume_summary(false, &[]), RESUME);
}
