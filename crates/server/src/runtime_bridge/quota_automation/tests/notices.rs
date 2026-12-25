//! When a notice is recorded, who gets it, and when it is withdrawn.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn crosses_once_per_period_and_ignores_inactive_sessions() {
    let (f, sid, inactive, first_reset, next_reset) = fixture().await;
    let rt = &f.service;
    send(&f, rt, &sid, "below").await;
    let runs = finished(&f, &sid, 1).await;
    assert_eq!(runs[0]["status"], "succeeded", "{runs:?}; warnings={:?}", f.events(&sid, "provider.warning"));
    rt.quota_tick(auth::now_ms()).unwrap();
    assert!(!f.events(&sid, "provider.warning").iter().any(|e| e["code"] == "QUOTA_HIGH"));
    send(&f, rt, &sid, "cross").await;
    finished(&f, &sid, 2).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    finished(&f, &sid, 4).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    assert_eq!(notices(&f, &sid, "quota.wrap").len(), 1);
    assert_eq!(notices(&f, &sid, "quota.handoff").len(), 1);
    assert!(notices(&f, &sid, "quota.handoff")[0]["notification"]["summary"].as_str().unwrap().contains("HANDOFF.md"));
    assert!(notices(&f, &sid, "quota.wrap")[0]["notification"]["summary"]
        .as_str()
        .unwrap()
        .contains("update the ledger"));
    let warnings = || {
        let events = f.events(&sid, "provider.warning");
        events.iter().filter(|e| e["code"] == "QUOTA_HIGH" && e["quota_bucket_id"] == "claude:weekly").count()
    };
    assert_eq!(warnings(), 2);
    assert!(f.events(&inactive, "provider.warning").is_empty());
    assert_eq!(wait_reset(&rt.store, &sid), Some(first_reset));
    send(&f, rt, &sid, "next-high").await;
    finished(&f, &sid, 5).await;
    // Even a still-high reading with a new reset cannot overwrite the due recovery.
    rt.quota_tick(first_reset + RESUME_SAFETY_MS).unwrap();
    finished(&f, &sid, 6).await;
    assert_eq!(notices(&f, &sid, "quota.resume").len(), 1);
    assert_eq!(notices(&f, &sid, "quota.wrap").len(), 1);
    rt.quota_tick(first_reset + RESUME_SAFETY_MS + 1).unwrap();
    finished(&f, &sid, 7).await;
    assert_eq!(notices(&f, &sid, "quota.wrap").len(), 2);
    assert_eq!(notices(&f, &sid, "quota.handoff").len(), 1);
    assert_eq!(warnings(), 3);
    assert_eq!(wait_reset(&rt.store, &sid), Some(next_reset));
}

#[harness_fixture_test::test]
async fn a_warning_names_a_bucket_of_the_usage_report() {
    let f = Fixture::new();
    let report = f.service.usage_get(json!({})).unwrap();
    let ids: Vec<_> = report["quota_buckets"].as_array().unwrap().iter().map(|b| &b["quota_bucket_id"]).collect();
    for name in ["claude:sdk", "claude:cli", "gpt:key", "agy:gemini"] {
        let account: QuotaAccount = name.parse().unwrap();
        assert_eq!(account.to_string(), name, "the text form that rows and events carry");
        assert!(ids.contains(&&json!(account.usage_bucket())), "{name}: {ids:?}");
    }
}

#[harness_fixture_test::test]
async fn gpt_reads_only_five_hour_and_weekly_codex_windows() {
    let f = Fixture::new();
    f.service.registry.chatgpt.set_test_account("fixture");
    let account = gpt_account(&f.service.registry).unwrap();
    let now = 1_000;
    f.service.registry.chatgpt.test_quota().lock().unwrap().observe_usage(
        &json!({"rate_limit":{
            "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":1900},
            "secondary_window":{"used_percent":91,"limit_window_seconds":604800,"reset_at":2000}
        },"additional_rate_limits":[{"metered_feature":"extra","rate_limit":{
            "primary_window":{"used_percent":100,"limit_window_seconds":18000,"reset_at":2000}
        }}]}),
        now,
    );
    let samples = cached_windows(&f.service.registry, &account, now);
    assert_eq!(
        samples.iter().map(|w| (w.period, w.used, w.reset)).collect::<Vec<_>>(),
        [(Period::Week, 91.0, 2_000_000), (Period::FiveHour, 90.0, 1_900_000)]
    );
    assert!(cached_windows(&f.service.registry, &account, now + 300_001).is_empty());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn account_switch_withdraws_the_queued_old_wrap_even_if_its_wait_was_rejected() {
    let f = Fixture::new();
    let rt = &f.service;
    let registry = &rt.registry;
    registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: "".into(),
        models: vec!["fixture".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    registry.chatgpt.set_test_account("old");
    let old = current_account(registry, "chatgpt", "fixture").unwrap();
    let sid = f.create();
    let now = auth::now_ms();
    let reset = now + 600_000;
    let add_wrap = |id: &str, account: &str| {
        let payload = json!({"kind":"quota.wrap","job_id":id,"job_kind":"quota.wrap","status":"ready",
            "summary":"wrap","provider_id":"chatgpt","model_id":"fixture","quota_account":account,"reset_at_ms":reset});
        rt.store.enqueue_job_notification(id, &sid, "quota.wrap", &payload.to_string(), now).unwrap();
        let row = rt
            .store
            .list_undelivered_job_notifications(Some(&sid))
            .unwrap()
            .into_iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(job_notifications::accept_notification(&rt.store, &rt.dispatcher, &row).unwrap().is_some());
    };
    add_wrap("old-wrap", &old.to_string());
    registry.chatgpt.set_test_account("new");
    let new = current_account(registry, "chatgpt", "fixture").unwrap();
    add_wrap("new-wrap", &new.to_string());
    assert_eq!(notices(&f, &sid, "quota.wrap").len(), 2);
    let (sid_tx, old_tx, new_tx) = (sid.clone(), old.clone(), new);
    rt.store
        .write_with(move |tx, _| {
            for account in [&old_tx, &new_tx] {
                tx.execute(WAIT, (&sid_tx, account, "chatgpt", "fixture", reset, true))?;
            }
            Ok(())
        })
        .unwrap();
    rt.quota_deliver_due(now).unwrap();
    rt.quota_deliver_due(now + 1).unwrap();
    let cancelled = f.events(&sid, "input.cancelled");
    assert_eq!(cancelled.len(), 1);
    assert_eq!(cancelled[0]["message_id"], "jmsg_old-wrap");
    assert_eq!(cancelled[0]["reason"], "quota_account_switched");
    let pending = rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap();
    assert_eq!(pending.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["new-wrap"]);
    assert!(f.model.requests.lock().unwrap().is_empty());
    f.shutdown().await;
}

/// 一条 AGY 通道，账号额度由 PerAccount 回答；`open` 时会话里有一个正在运行的 AGY 回合。
/// An AGY route whose quota PerAccount answers; with `open` the session has a running AGY turn.
fn agy_route(f: &Fixture, accounts: &[&str]) -> (String, Arc<AgyBridge>, Arc<crate::usage::tests::PerAccount>) {
    let registry = &f.service.registry;
    crate::usage::tests::write_agy_accounts(registry.agy_accounts.accounts_root(), accounts);
    let runner = Arc::new(crate::usage::tests::PerAccount::default());
    let bridge = Arc::new(AgyBridge::with_runner(Default::default(), runner.clone()));
    registry.set_agy_bridge(Arc::clone(&bridge));
    registry.register(ProviderEntry {
        id: "agy-fixture".into(),
        kind: "agy".into(),
        base_url: "".into(),
        models: vec!["gemini-fixture".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    (f.create(), bridge, runner)
}

fn open_agy_turn(f: &Fixture, sid: &str) {
    let sid = sid.to_owned();
    f.service.store.write_with(move |tx, _| {
        tx.execute("UPDATE session SET backend_id='agy-fixture',model_id='gemini-fixture',state='running' WHERE id=?1", [&sid])?;
        tx.execute("INSERT INTO run(id,session_id,epoch_no,tier,backend_id,model_id,thinking_level,state,budget_json,authorization_json,started_at_ms)
            VALUES ('agy-open',?1,1,'low','agy-fixture','gemini-fixture','low','running','{}','{}',0)", [&sid])?;
        Ok(())
    }).unwrap();
}

#[harness_fixture_test::test]
async fn agy_quota_is_probed_only_while_an_agy_turn_is_open() {
    let f = Fixture::new();
    let rt = &f.service;
    let (sid, bridge, runner) = agy_route(&f, &[]);
    let probes = || runner.0.load(Ordering::SeqCst);
    rt.quota_tick(auth::now_ms()).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(probes(), 0, "each probe is a process of about 200 MB");
    open_agy_turn(&f, &sid);
    rt.quota_tick(auth::now_ms()).unwrap();
    bridge.query_usage().await.unwrap();
    assert_eq!(probes(), 1);
    // 额度样本缓存几分钟；手动刷新不等它过期 / A sample is kept for minutes; a manual refresh does not wait for that.
    assert_eq!(rt.usage_get(json!({})).unwrap()["refreshing"], false);
    assert_eq!(rt.usage_get(json!({"refresh":true})).unwrap()["refreshing"], true);
    let _ = std::fs::remove_dir_all(rt.registry.agy_accounts.accounts_root());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn an_agy_account_with_a_spare_one_warns_without_telling_the_model_to_stop() {
    let f = Fixture::new();
    let rt = &f.service;
    let (sid, bridge, _) = agy_route(&f, &["high", "spare"]);
    open_agy_turn(&f, &sid);
    let accounts = &rt.registry.agy_accounts;
    bridge.query_usage_for(Some(&accounts.account_dir("slot-high"))).await.unwrap();
    let now = auth::now_ms();
    rt.quota_tick(now).unwrap();
    assert_eq!(f.events(&sid, "provider.warning").len(), 1);
    assert_eq!(wait_reset(&rt.store, &sid), None);
    assert!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    // 没有备用账号时照旧收尾并等重置 / Without a spare account it wraps up and waits for the reset as before.
    accounts.delete_account("spare").unwrap();
    rt.quota_tick(now + 1).unwrap();
    assert!(wait_reset(&rt.store, &sid).is_some());
    let _ = std::fs::remove_dir_all(accounts.accounts_root());
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn available_alternate_at_quota_threshold_warns_without_telling_the_model_to_stop() {
    let f = Fixture::new();
    let rt = &f.service;
    let registry = &rt.registry;
    registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: "".into(),
        models: vec!["fixture".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    registry.chatgpt.set_test_account("active");
    registry.chatgpt.set_test_quota_alternate(true);
    let account = current_account(registry, "chatgpt", "fixture").unwrap();
    let sid = f.create();
    let now = auth::now_ms();
    let reset = now + 600_000;
    registry.chatgpt.test_quota().lock().unwrap().observe_usage(
        &json!({"rate_limit":{
            "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":reset/1000}
        }}),
        now,
    );
    let stream = sid.clone();
    rt.store
        .write_with(move |tx, _| {
            tx.execute(
                "UPDATE session SET backend_id='chatgpt',model_id='fixture',state='running' WHERE id=?1",
                [stream],
            )?;
            Ok(())
        })
        .unwrap();
    rt.quota_tick(now).unwrap();
    rt.quota_tick(now + 1).unwrap();
    let warnings = f.events(&sid, "provider.warning");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["quota_bucket_id"], "gpt:subscription");
    assert_eq!(wait_reset(&rt.store, &sid), None);
    assert!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());
    assert!(f.model.requests.lock().unwrap().is_empty());

    registry.chatgpt.set_test_quota_alternate(false);
    let target = Target { sid: sid.clone(), account, provider: "chatgpt".into(), model: "fixture".into() };
    record_notice(rt, &target, Window { period: Period::FiveHour, used: 90.0, reset }, now + 2, false).unwrap();
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    assert_eq!(rt.store.list_undelivered_job_notifications(Some(&sid)).unwrap()[0].kind, "quota.wrap");
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn chatgpt_quota_wrap_is_ignored_after_account_switch_but_resume_runs() {
    use harness_types::{Message, NativeItem, PreparedRequest};
    let f = Fixture::new();
    let registry = &f.service.registry;
    registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: "".into(),
        models: vec!["fixture".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    registry.chatgpt.set_test_account("old");
    let account = current_account(registry, "chatgpt", "fixture").unwrap();
    let payload = json!({"kind":"quota.wrap","provider_id":"chatgpt","model_id":"fixture","quota_account":account});
    assert!(route_matches(registry, &payload));
    assert!(!stale_chatgpt_wrap(registry, &payload));
    registry.chatgpt.set_test_account("new");
    assert!(stale_chatgpt_wrap(registry, &payload));
    let mut resume = payload.clone();
    resume["kind"] = json!("quota.resume");
    assert!(route_matches(registry, &resume));
    for (i, notice) in [payload, resume].into_iter().enumerate() {
        let mut message: Message = serde_json::from_value(json!({
            "id":"notice", "seq":0, "role":"user", "blocks":[{"type":"text","text":"quota recovery test"}],
            "source":{"kind":"core_synthetic"}, "extracted_notes":[], "skeletal_summary":"", "is_pinned":false, "complete":true, "native_items":[]
        })).unwrap();
        message.native_items.push(NativeItem {
            backend: "harness".into(),
            kind: "job_notification".into(),
            payload: notice,
        });
        let request = PreparedRequest {
            session_id: f.create().into(),
            run_id: format!("quota-{i}").into(),
            step_id: "step".into(),
            provider_id: "chatgpt".into(),
            model_id: "fixture".into(),
            tier: Tier::Low,
            thinking: ThinkingLevel::Low,
            quota_bucket_id: "chatgpt:default".into(),
            system_layers: vec![],
            messages: vec![message],
            tools_schema: json!({"tools":[]}),
            max_output_tokens: 16,
        };
        let run_id = request.run_id.to_string();
        let result = RuntimeBackend::run_step(registry.as_ref(), request, CancellationToken::new()).await;
        assert!(result.is_ok(), "unexpected provider error: {:?}", result.err());
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute("UPDATE run SET state=?2 WHERE id=?1", (run_id, "succeeded"))?;
                Ok(())
            })
            .unwrap();
    }
    let started = f.model.requests.lock().unwrap().clone();
    assert_eq!(started.len(), 2);
    assert!(started[0].messages.iter().all(|m| m.native_items.iter().all(|i| i.kind != "job_notification")));
    let switched = serde_json::to_string(&started[0].messages).unwrap();
    assert!(switched.contains("The notice to wrap up for the quota of the old ChatGPT account is withdrawn"));
    assert!(!switched.contains("quota recovery test"));
    assert!(started[1].messages.iter().any(|m| m.native_items.iter().any(|i| i.kind == "job_notification")));
    f.shutdown().await;
}

/// The 90% wrap-up notice must not wait for a long turn to finish: quota_deliver_due wakes the
/// worker urgently, which steers the notice in at the next step boundary and delivers it.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_wrap_notice_steers_into_a_long_turn_and_is_delivered() {
    use crate::runtime_bridge::job_notifications::notification_policy;
    let (f, _, _, reset, _) = fixture().await;
    let sid = f.create();
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("a"),
            name: "read".into(),
            input: json!({"path":"missing-a"}),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("b"),
            name: "read".into(),
            input: json!({"path":"missing-b"}),
        }],
        vec![ModelEvent::TextDelta { text: "long turn done".into() }],
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "long",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"long work"}]}),
            ),
        )
        .await
        .unwrap();
    until("a request to the model", || !f.model.started_requests.lock().unwrap().is_empty()).await;
    let payload = json!({"job_id":"quota.wrap:t","job_kind":"quota.wrap","status":"ready","summary":"QUOTA wrap up",
        "quota_account":"claude:sdk","provider_id":PROVIDER,"model_id":MODEL,"reset_at_ms":reset})
    .to_string();
    let s2 = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            harness_store::enqueue_job_notification_in_tx(tx, "wrap-1", &s2, "quota.wrap", &payload, auth::now_ms())?;
            Ok(())
        })
        .unwrap();
    f.service.quota_deliver_due(auth::now_ms()).unwrap();
    let drive = async {
        loop {
            gate.notify_waiters();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let verify = async {
        let runs = finished(&f, &sid, 2).await;
        assert_eq!(runs[0]["reason"], "user_steered", "{runs:?}");
        assert_eq!(runs[1]["status"], "succeeded", "{runs:?}");
        // The long turn's later steps never ran.
        assert!(f.model.scripts.lock().unwrap().len() >= 2);
        let delivered: Option<i64> = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row("SELECT delivered_at FROM job_notification WHERE id='wrap-1'", [], |r| r.get(0))?)
            })
            .unwrap();
        assert!(delivered.is_some());
        assert_eq!(notices(&f, &sid, "quota.wrap")[0]["requested_delivery"], "steer");
    };
    tokio::select! { _ = drive => unreachable!(), _ = verify => {} }
    assert_eq!(notification_policy("quota.wrap"), Some(harness_runtime::InputPolicy::Steer));
    assert_eq!(notification_policy("job.bridge"), None);
    assert_eq!(notification_policy("quota.resume"), None);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_confirmed_five_hour_wrap_reports_the_scheduled_pause() {
    let (f, sid, _, reset, _) = fixture().await;
    let rt = &f.service;
    send(&f, rt, &sid, "cross").await;
    finished(&f, &sid, 1).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    let runs = finished(&f, &sid, 3).await;
    assert_eq!(notices(&f, &sid, "quota.wrap").len(), 1);
    assert_eq!(notices(&f, &sid, "quota.handoff").len(), 1);
    assert_eq!(runs.iter().filter(|r| r["reason"] == "quota_paused").count(), 1, "{runs:?}");
    assert!(runs.iter().all(|r| r["status"] == "succeeded"));
    assert_eq!(wait_reset(&rt.store, &sid), Some(reset));
    // The old wait does not turn a subsequent real user turn into a pause.
    send(&f, rt, &sid, "check").await;
    assert_ne!(finished(&f, &sid, 4).await[3]["reason"], "quota_paused");
    rt.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_ne!(finished(&f, &sid, 5).await[4]["reason"], "quota_paused");
    assert_eq!(notices(&f, &sid, "quota.resume").len(), 1);
    f.shutdown().await;
}
