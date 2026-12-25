//! What the keep-alive of a cache learns about quotas.

use super::*;

#[test]
fn keeper_ignores_old_or_unknown_windows_without_changing_quota_automation() {
    let now = 1_000_000;
    assert!(QuotaUse::Keeper.accepts(Some(now - 300_000), now));
    for old in [None, Some(now - 300_001), Some(now + 60_000)] {
        assert!(!QuotaUse::Keeper.accepts(old, now));
        assert!(QuotaUse::Automation.accepts(old, now));
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_cache_keeper_stops_at_reported_five_hour_limit() {
    let clock = Arc::new(harness_types::ManualClock::new(auth::now_ms()));
    let (f, reporter, idle, _, _) = fixture_from(Fixture::with_clock(clock.clone())).await;
    let registry = &f.service.registry;
    let request = PreparedRequest {
        session_id: SessionId::new(&idle),
        run_id: RunId::new("keeper"),
        step_id: StepId::new("keeper"),
        provider_id: ProviderId::new(PROVIDER),
        model_id: MODEL.into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: "claude:weekly".into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 16,
    };
    // Go through the bridge's NDJSON event and normalized account report, not a hand-built bucket.
    for (i, (prompt, expected)) in
        [("below", Some(89.9)), ("keeper-weekly-only", None), ("cross", Some(90.0))].into_iter().enumerate()
    {
        send(&f, &f.service, &reporter, prompt).await;
        assert_eq!(finished(&f, &reporter, i + 1).await[i]["status"], "succeeded");
        assert_eq!(registry.keeper_quota(&request), expected, "{prompt}");
    }

    // At 90% an otherwise due SDK fork must stop before the provider request or metering event.
    let interval = registry.keeper_policy(&request).effective_interval_secs();
    registry.child_cache_start(request);
    registry.child_cache_request_usage(&idle, 8_000, 0);
    clock.advance_ms(interval as i64 * 1000);
    assert!(registry.finish_child_cache(&idle));
    assert_eq!(registry.cache_keepalive.status.lock().unwrap()[&idle]["reason"], "quota_limit");
    let task = registry.cache_keepalive.child_tasks.lock().unwrap().remove(&idle);
    if let Some(task) = task {
        tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    }
    assert!(f.events(&idle, "cache.keepalive").is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeper_retry_reset_ignores_other_accounts_routes_and_proactive_wraps() {
    let (f, parent, child, reset, _) = fixture().await;
    let reg = &f.service.registry;
    let now = reg.clock.now_ms();
    let account = current_account(reg, PROVIDER, MODEL).unwrap();
    let (p, c, a) = (parent.clone(), child.clone(), account.clone());
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(WAIT, (&c, "unrelated-account", PROVIDER, MODEL, reset, true))?;
            tx.execute(WAIT, (&c, &a, PROVIDER, "unrelated-model", reset, true))?;
            tx.execute(WAIT, (&p, &a, PROVIDER, MODEL, reset, false))?;
            Ok(())
        })
        .unwrap();
    let hint = |now| reg.keeper_reported_reset_at_ms(&child, Some(&parent), PROVIDER, MODEL, now);
    assert_eq!(hint(now), None);

    let p = parent.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute(WAIT, (&p, &account, PROVIDER, MODEL, reset, true))?;
            Ok(())
        })
        .unwrap();
    assert_eq!(hint(now), Some(reset));
    assert_eq!(hint(reset), None, "a past or reached reset is not a lockout");
    assert_eq!(reg.keeper_reported_reset_at_ms(&child, None, PROVIDER, MODEL, now), None);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeper_quota_wake_only_for_subscription_waits_and_expires() {
    let (f, sid, _, reset, _) = fixture().await;
    let reg = &f.service.registry;
    assert_eq!(reg.keeper_quota_wake_for(PROVIDER, &sid), None);
    let s = sid.clone();
    f.service.store.write_with(move |tx, _| {
        tx.execute("INSERT INTO quota_wait(session_id,account,provider_id,model_id,reset_at_ms,rejected) VALUES (?1,'claude:x',?2,?3,?4,0)",
            (&s, PROVIDER, MODEL, reset))?;
        Ok(())
    }).unwrap();
    let wake = reg.keeper_quota_wake_for(PROVIDER, &sid).unwrap() as i64;
    let expected = (reset + RESUME_SAFETY_MS - auth::now_ms()) / 1000;
    assert!((expected - 2..=expected + 2).contains(&wake), "{wake} vs {expected}");
    // Metered API providers keep their behaviour.
    assert_eq!(reg.keeper_quota_wake_for("test", &sid), None);
    // A wait long overdue no longer exempts the keeper.
    let s = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE quota_wait SET reset_at_ms=?2 WHERE session_id=?1", (&s, auth::now_ms() - 3_600_000))?;
            Ok(())
        })
        .unwrap();
    assert_eq!(reg.keeper_quota_wake_for(PROVIDER, &sid), None);
}
