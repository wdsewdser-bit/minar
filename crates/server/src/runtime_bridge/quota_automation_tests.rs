use super::*;
use crate::runtime_bridge::test_support::{command, until, Fixture};

pub(super) const PROVIDER: &str = "claude-fixture";
pub(super) const MODEL: &str = "claude-haiku-5-5";

pub(super) async fn fixture() -> (Fixture, String, String, i64, i64) {
    fixture_from(Fixture::new()).await
}

async fn fixture_from(f: Fixture) -> (Fixture, String, String, i64, i64) {
    let first_reset = auth::now_ms() + 240_000;
    let next_reset = first_reset + 18_000_000;
    let path = f._dir.path().join("quota-automation-bridge.mjs");
    std::fs::write(
        &path,
        MOCK.replace("FIRST_RESET", &first_reset.to_string()).replace("NEXT_RESET", &next_reset.to_string()),
    )
    .unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(path),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge);
    f.service.registry.register(ProviderEntry {
        id: PROVIDER.into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec![MODEL.into()],
        has_key: true,
        provider: None,
    });
    let session = |id| {
        f.service
            .session_create(
                &f.admin,
                command(
                    id,
                    json!({
                        "workspace_id":"isolated", "explicit_model":format!("{PROVIDER}/{MODEL}"), "thinking":"low",
                        "features_override":{"enable_prefetch":false,"enable_turn_quota":false}
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let sid = session("create-active");
    let inactive = session("create-inactive");
    (f, sid, inactive, first_reset, next_reset)
}

const MOCK: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = value => console.log(JSON.stringify(value));
const file = name => new URL('./' + name, import.meta.url);
let n = 0, rejectResume = false, child;
const observed = (id, used, reset) => ({ id, used_percent:used, reset_at_ms:reset, observed_at_ms:Date.now(), source:'claude:usage' });
const meter = (used, reset) => emit({type:'event',event:'quota',data:{stale:false,observed_at_ms:Date.now(),windows:[
  observed('five_hour',used,reset), observed('seven_day',used, NEXT_RESET + 604800000),
]}});
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  const send = result => emit({type:'response',id:r.id,ok:true,result});
  if (r.op === 'initialize') return send({state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}});
  if (r.op === 'steer') {
    const refused = fs.existsSync(file('refuse-steer'));
    fs.appendFileSync(file('steers.jsonl'), JSON.stringify({content:p.content,refused}) + '\n');
    if (refused) return emit({type:'response',id:r.id,ok:false,error:{code:'HANDOFF_IN_PROGRESS',message:'Context window is switching'}});
    send({queued:true});
    const { env } = child.mcp_servers.harness;
    const response = await fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST',headers:{'content-type':'application/json',
      'x-harness-mcp-token':env.HARNESS_MCP_TOKEN,'x-harness-mcp-catalog':child.context_handoff?.catalog_id ?? env.HARNESS_MCP_CATALOG},
      body:JSON.stringify({tool:'read',arguments:{path:'missing.txt',rationale:'use a tool after the notice'}})});
    return fs.writeFileSync(file('tool-result.json'), await response.text());
  }
  send({accepted:true});
  if (r.op !== 'send_turn') return;
  const prompt = p.prompt ?? '';
  if (prompt.includes('child-works')) {
    child = p;
    fs.writeFileSync(file('child-running'), '');
    while (!fs.existsSync(file('finish-child'))) await new Promise(done => setTimeout(done, 10));
  }
  if (prompt === 'below') meter(89.9, FIRST_RESET);
  if (prompt === 'cross') meter(90, FIRST_RESET);
  if (prompt === 'keeper-weekly-only') emit({type:'event',event:'quota',data:{stale:false,observed_at_ms:Date.now(),windows:[observed('seven_day',99,NEXT_RESET)]}});
  if (prompt === 'next-high') meter(97, NEXT_RESET);
  if (prompt === 'arm-resume-rejection') rejectResume = true;
  const retry = rejectResume && prompt.includes('额度已恢复，请读账本继续');
  if (retry) rejectResume = false;
  const rejected = prompt === 'reject' || retry;
  if (!rejected) emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'quota-fixture',uuid:'reply-'+(++n),message:{content:[{type:'text',text:prompt.includes('额度已恢复，请读账本继续')?'mock-resumed':'ok'}]}}});
  emit({type:'event',event:'turn_completed',data:{session_id:'quota-fixture',is_error:rejected,result_text:rejected?'HTTP 429 '+ JSON.stringify({error:{reset_at_ms:retry ? NEXT_RESET : FIRST_RESET}}):undefined}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#;

pub(super) async fn send(f: &Fixture, runtime: &RuntimeService, sid: &str, id: &str) {
    runtime
        .turn_send(
            &f.admin,
            command(
                id,
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]
                }),
            ),
        )
        .await
        .unwrap();
}

pub(super) async fn finished(f: &Fixture, sid: &str, count: usize) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let events = f.events(sid, "run.finished");
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} finished turns; got {:?}", f.events(sid, "run.finished")))
}

async fn turn_ultra_off(f: &Fixture, sid: &str) {
    // 上一回合的收尾事件可能还在落盘，版本冲突就按最新序号重试。
    // The previous turn may still be appending events; retry on a revision conflict.
    tokio::time::timeout(Duration::from_secs(30), async {
        for attempt in 0.. {
            let params = command(
                &format!("ultra-off-{attempt}"),
                json!({"session_id":sid,"expected_seq":f.seq(sid),"patch":{"ultra":false}}),
            );
            match f.service.session_update(&f.admin, params).await {
                Ok(_) => break,
                Err(error) if error.code == -32005 => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("turning Ultra off failed: {error:?}"),
            }
        }
    })
    .await
    .expect("session kept changing while turning Ultra off");
}

pub(super) fn wait_reset(store: &Store, sid: &str) -> Option<i64> {
    store
        .read_with(|c| {
            let mut q = c.prepare("SELECT reset_at_ms FROM quota_wait WHERE session_id=?1")?;
            let mut rows = q.query([sid])?;
            Ok(if let Some(row) = rows.next()? { Some(row.get(0)?) } else { None })
        })
        .unwrap()
}

/// What the stream says about telling a running child to wrap up.
pub(super) fn child_notices(f: &Fixture, sid: &str) -> Vec<Value> {
    f.events(sid, "provider.warning").into_iter().filter(|e| e["code"] == "QUOTA_CHILD_NOTICE").collect()
}

fn notices(f: &Fixture, sid: &str, kind: &str) -> Vec<Value> {
    f.events(sid, "input.enqueued").into_iter().filter(|e| e["notification"]["kind"] == kind).collect()
}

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
    assert!(notices(&f, &sid, "quota.wrap")[0]["notification"]["summary"].as_str().unwrap().contains("台账"));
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
    for account in ["claude:sdk", "claude:cli", "gpt:key", "agy:gemini"] {
        assert!(ids.contains(&&json!(usage_bucket(account))), "{account}: {ids:?}");
    }
}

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
            next_turn: None,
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
    assert!(summary.contains("以下子代理因额度收尾暂停：scan") && summary.contains("resume"), "{summary}");
    assert!(!summary.contains("old-lead") && !summary.contains("completed-team-once"), "{summary}");
    assert!(f.events(&child, "run.started").is_empty());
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
            Some((&account, PROVIDER, MODEL)),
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
                    Some((&account, PROVIDER, model)),
                    false,
                    auth::now_ms(),
                )
            })
            .unwrap()
    };
    assert!(allowed(&other, "another-model"));
    assert!(!allowed(&other, MODEL));
    assert!(!allowed(&sid, "another-model"), "a session's own rejection still covers its account");
    assert!(!hold_shared_job_wake(&rt.store, &other, &account, PROVIDER, "another-model").unwrap());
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
    assert!(hold_shared_job_wake(&rt.store, &other, &account, PROVIDER, MODEL).unwrap());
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
            Some((&account, PROVIDER, MODEL)),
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
    assert!(cards[0]["notification"]["summary"].as_str().unwrap().contains("额度已恢复，请读账本继续"));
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

#[harness_fixture_test::test]
async fn gpt_reads_only_five_hour_and_weekly_codex_windows() {
    let f = Fixture::new();
    f.service.registry.chatgpt.set_test_account("fixture");
    let account = format!("gpt:{}", blake3::hash(b"fixture").to_hex());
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
    add_wrap("old-wrap", &old);
    registry.chatgpt.set_test_account("new");
    let new = current_account(registry, "chatgpt", "fixture").unwrap();
    add_wrap("new-wrap", &new);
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
    record_notice(&rt.dispatcher, &target, Window { period: Period::FiveHour, used: 90.0, reset }, now + 2, false)
        .unwrap();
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

#[harness_fixture_test::test]
async fn settings_are_enabled_by_default_and_patch_persisted() {
    let f = Fixture::new();
    let defaults = json!({"config":{"enabled":true,"threshold_percent":90,"credits_fallback":false}});
    assert_eq!(f.service.quota_automation_get().unwrap(), defaults);
    assert!(f.service.quota_automation_set(&f.admin, json!({"config":{"threshold_percent":0}})).is_err());
    f.service.quota_automation_set(&f.admin, json!({"config":{"enabled":false}})).unwrap();
    f.service.quota_automation_set(&f.admin, json!({"config":{"threshold_percent":93}})).unwrap();
    f.service.quota_automation_set(&f.admin, json!({"config":{"credits_fallback":true}})).unwrap();
    assert_eq!(
        f.restart().quota_automation_get().unwrap(),
        json!({"config":{"enabled":false,"threshold_percent":93,"credits_fallback":true}})
    );
    f.shutdown().await;
}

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

pub(super) fn fixture_lead(f: &Fixture, root: &str, id: &str, native_claude: bool) {
    use harness_store::{
        job_notifications::BackgroundSubagentJob,
        team::{TeamCardSpec, TeamKind},
    };
    let (root, id) = (root.to_owned(), id.to_owned());
    f.service.store.write_with(move |tx,_| {
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES (?1,'session',0)", [&id])?;
        tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,
            policy_json,settings_json,state,created_at_ms,updated_at_ms,active_tier,baseline_tier)
            SELECT ?1,workspace_id,id,?1,backend_id,model_id,features_json,policy_json,
            json_set(settings_json,'$.api_child',json_object('readonly',json('true'),'native_claude',json(?3),'max_rollovers',0)),
            'idle',0,0,active_tier,baseline_tier FROM session WHERE id=?2",
            (&id,&root,if native_claude { "true" } else { "false" }))?;
        BackgroundSubagentJob {id:format!("job-{id}"),parent:root,child:id,origin_run:"fixture-board".into(),
            call:"fixture-lead".into(),team:Some(TeamCardSpec {task:"Read offline fixture".into(),needs:None,acceptance:None})}
            .insert_with_kind(tx, 1, TeamKind::Lead)?;
        Ok(())
    }).unwrap();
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
    assert!(gpt.starts_with("gpt:") && claude.starts_with("claude:"));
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
    for (sid, banner) in
        [(lead, "订阅额度提醒：周额度已用 90.0%。"), (root.as_str(), "订阅额度提醒：一个直属分支的周额度已用 90.0%。")]
    {
        let warnings = f.events(sid, "provider.warning");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["code"], "QUOTA_HIGH");
        assert_eq!(warnings[0]["quota_bucket_id"], "claude:weekly");
        assert_eq!(warnings[0]["message"], banner);
        assert_eq!(warnings[0]["reset_at_ms"], reset);
        let inbox = rt.store.read_with(|db| harness_store::team::offer_window(db, sid)).unwrap().unwrap().text;
        assert!(inbox.contains("提醒生成时的读数"), "{inbox}");
        assert!(inbox.contains(&harness_types::clock::utc_iso(reset)), "{inbox}");
    }
}

fn pause_target(provider: &str, model: &str, thinking: ThinkingLevel) -> harness_runtime::ResolvedModelTarget {
    harness_runtime::ResolvedModelTarget {
        provider_id: provider.into(),
        model_id: model.into(),
        thinking,
        tier: Tier::Low,
        alias: None,
    }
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
    record_notice(&rt.dispatcher, &target, Window { period: Period::FiveHour, used: 90.0, reset }, now, false).unwrap();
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
    assert!(wrap.contains("等额度重置"));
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
            Some((&account, "chatgpt", harness_providers::chatgpt::persistent::MODEL)),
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

/// Persistent run bound to a full account; returns (quota_notice rows, wait reset) after one tick.
async fn credits_persistent_tick(fallback: bool, credits: bool, alternate: bool, switch: bool) -> (i64, Option<i64>) {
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
            "rate_limit":{"primary_window":{"used_percent":100,"limit_window_seconds":18000,"reset_at":reset/1000}}
        }),
        now,
    );
    let account = gpt_account(&rt.registry).unwrap();
    rt.quota_tick_with_switch(now, switch.then_some(account.as_str())).unwrap();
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
async fn persistent_run_on_credits_stays_until_subscription_recovers() {
    // Switch off: a full account stops the run exactly as before, credits or not.
    assert_eq!(credits_persistent_tick(false, true, false, false).await.0, 1);
    // Switch on, credits, no subscription account with quota: keep running on credits.
    assert_eq!(credits_persistent_tick(true, true, false, false).await, (0, None));
    // Switch on but credits unknown/none: the run stops.
    assert_eq!(credits_persistent_tick(true, false, false, false).await.0, 1);
    // Switch on, on credits, a subscription account recovered: wrap up for a switch-back.
    let (rows, wait) = credits_persistent_tick(true, true, true, true).await;
    assert_eq!(rows, 1);
    assert!(wait.is_some());
}

#[test]
fn the_resume_text_names_the_subagents_when_only_they_were_paused() {
    let names = vec!["art12".to_owned()];
    let child_only = resume_summary(false, &names);
    assert!(
        child_only.starts_with("子代理 art12")
            && child_only.contains("本会话自身没有暂停")
            && child_only.contains("resume"),
        "{child_only}"
    );
    assert!(!child_only.contains("请读账本继续"));
    let own = resume_summary(true, &names);
    assert!(own.starts_with(RESUME) && own.contains("以下子代理因额度收尾暂停：art12"));
    assert_eq!(resume_summary(false, &[]), RESUME);
}
