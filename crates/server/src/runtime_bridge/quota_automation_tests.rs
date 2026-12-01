use super::*;
use crate::runtime_bridge::w11_review_tests::{command, Fixture};

const PROVIDER: &str = "claude-fixture";
const MODEL: &str = "claude-haiku-5-5";

async fn fixture() -> (Fixture, String, String, i64, i64) {
    let f = Fixture::new();
    let first_reset = auth::now_ms() + 240_000;
    let next_reset = first_reset + 18_000_000;
    let path = f._dir.path().join("quota-automation-bridge.mjs");
    std::fs::write(
        &path,
        MOCK.replace("FIRST_RESET", &first_reset.to_string())
            .replace("NEXT_RESET", &next_reset.to_string()),
    )
    .unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(
        harness_providers::ClaudeBridgeConfig {
            bridge_script: Some(path),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        },
    ));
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
        f.service.session_create(&f.admin, command(id, json!({
        "workspace_id":"isolated", "explicit_model":format!("{PROVIDER}/{MODEL}"), "thinking":"low",
        "features_override":{"enable_prefetch":false,"enable_turn_quota":false}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned()
    };
    let sid = session("create-active");
    let inactive = session("create-inactive");
    (f, sid, inactive, first_reset, next_reset)
}

const MOCK: &str = r#"
import readline from 'node:readline';
const emit = value => console.log(JSON.stringify(value));
let n = 0;
const observed = (id, used, reset) => ({ id, used_percent:used, reset_at_ms:reset, observed_at_ms:Date.now(), source:'claude:usage' });
const meter = (used, reset) => emit({type:'event',event:'quota',data:{stale:false,observed_at_ms:Date.now(),windows:[
  observed('five_hour',used,reset), observed('seven_day',used, NEXT_RESET + 604800000),
]}});
readline.createInterface({input:process.stdin}).on('line', line => {
  const r = JSON.parse(line), p = r.params ?? {};
  const send = result => emit({type:'response',id:r.id,ok:true,result});
  if (r.op === 'initialize') return send({state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}});
  send({accepted:true});
  if (r.op !== 'send_turn') return;
  const prompt = p.prompt ?? '';
  if (prompt === 'below') meter(89.9, FIRST_RESET);
  if (prompt === 'cross') meter(90, FIRST_RESET);
  if (prompt === 'next-high') meter(97, NEXT_RESET);
  const rejected = prompt === 'reject';
  if (!rejected) emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'quota-fixture',uuid:'reply-'+(++n),message:{content:[{type:'text',text:prompt.includes('额度已恢复，请读账本继续')?'mock-resumed':'ok'}]}}});
  emit({type:'event',event:'turn_completed',data:{session_id:'quota-fixture',is_error:rejected,result_text:rejected?'HTTP 429 '+ JSON.stringify({error:{reset_at_ms:FIRST_RESET}}):undefined}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#;

async fn send(f: &Fixture, runtime: &RuntimeService, sid: &str, id: &str) {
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

async fn finished(f: &Fixture, sid: &str, count: usize) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let events = f.events(sid, "run.finished");
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "expected {count} finished turns; got {:?}",
            f.events(sid, "run.finished")
        )
    })
}

fn wait_reset(store: &Store, sid: &str) -> Option<i64> {
    store
        .read_with(|c| {
            let mut q = c.prepare("SELECT reset_at_ms FROM quota_wait WHERE session_id=?1")?;
            let mut rows = q.query([sid])?;
            Ok(if let Some(row) = rows.next()? {
                Some(row.get(0)?)
            } else {
                None
            })
        })
        .unwrap()
}

fn notices(f: &Fixture, sid: &str, kind: &str) -> Vec<Value> {
    f.events(sid, "input.enqueued")
        .into_iter()
        .filter(|e| e["notification"]["kind"] == kind)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crosses_once_per_period_and_ignores_inactive_sessions() {
    let (f, sid, inactive, first_reset, next_reset) = fixture().await;
    let rt = &f.service;
    send(&f, rt, &sid, "below").await;
    let runs = finished(&f, &sid, 1).await;
    assert_eq!(
        runs[0]["status"],
        "succeeded",
        "{runs:?}; warnings={:?}",
        f.events(&sid, "provider.warning")
    );
    rt.quota_tick(auth::now_ms()).unwrap();
    assert!(!f
        .events(&sid, "provider.warning")
        .iter()
        .any(|e| e["code"] == "QUOTA_HIGH"));
    send(&f, rt, &sid, "cross").await;
    finished(&f, &sid, 2).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    finished(&f, &sid, 4).await;
    rt.quota_tick(auth::now_ms()).unwrap();
    assert_eq!(notices(&f, &sid, "quota.wrap").len(), 1);
    assert_eq!(notices(&f, &sid, "quota.handoff").len(), 1);
    assert!(
        notices(&f, &sid, "quota.handoff")[0]["notification"]["summary"]
            .as_str()
            .unwrap()
            .contains("HANDOFF.md")
    );
    assert!(
        notices(&f, &sid, "quota.wrap")[0]["notification"]["summary"]
            .as_str()
            .unwrap()
            .contains("台账")
    );
    let warnings = || {
        f.events(&sid, "provider.warning")
            .into_iter()
            .filter(|e| e["code"] == "QUOTA_HIGH")
            .count()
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES (?1,'true')",
                [&key],
            )?;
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
    assert!(restarted
        .store
        .list_undelivered_job_notifications(Some(&sid))
        .unwrap()
        .is_empty());
    assert!(notices(&f, &sid, "quota.resume").is_empty());
    send(&f, &restarted, &sid, "manual-success").await;
    assert_eq!(finished(&f, &sid, 2).await[1]["status"], "succeeded");
    assert!(!restarted
        .store
        .read_with(|c| harness_store::job_notifications::job_wakes_paused(c, &sid))
        .unwrap());
    restarted.quota_tick(reset + RESUME_SAFETY_MS - 1).unwrap();
    assert_eq!(wait_reset(&restarted.store, &sid), Some(reset));
    restarted.quota_tick(reset + RESUME_SAFETY_MS).unwrap();
    assert_eq!(finished(&f, &sid, 3).await[2]["status"], "succeeded");
    assert_eq!(wait_reset(&restarted.store, &sid), None);
    let cards = notices(&f, &sid, "quota.resume");
    assert_eq!(cards.len(), 1);
    assert!(cards[0]["notification"]["summary"]
        .as_str()
        .unwrap()
        .contains("额度已恢复，请读账本继续"));
    assert!(f
        .events(&sid, "message.finalized")
        .iter()
        .any(|e| e["text"] == "mock-resumed"));
    restarted
        .quota_tick(reset + RESUME_SAFETY_MS + 10_000)
        .unwrap();
    assert_eq!(notices(&f, &sid, "quota.resume").len(), 1);
}

#[tokio::test]
async fn gpt_reads_only_five_hour_and_weekly_codex_windows() {
    let f = Fixture::new();
    let now = 1_000;
    f.service
        .registry
        .chatgpt
        .quota
        .lock()
        .unwrap()
        .observe_usage(
            &json!({"rate_limit":{
                "primary_window":{"used_percent":90,"limit_window_seconds":18000,"reset_at":1900},
                "secondary_window":{"used_percent":91,"limit_window_seconds":604800,"reset_at":2000}
            },"additional_rate_limits":[{"metered_feature":"extra","rate_limit":{
                "primary_window":{"used_percent":100,"limit_window_seconds":18000,"reset_at":2000}
            }}]}),
            now,
        );
    let samples = cached_windows(&f.service.registry, "gpt:fixture", now);
    assert_eq!(
        samples
            .iter()
            .map(|w| (w.period, w.used, w.reset))
            .collect::<Vec<_>>(),
        [
            (Period::Week, 91.0, 2_000_000),
            (Period::FiveHour, 90.0, 1_900_000)
        ]
    );
    assert!(cached_windows(&f.service.registry, "gpt:fixture", now + 300_001).is_empty());
    f.shutdown().await;
}

#[tokio::test]
async fn settings_are_enabled_by_default_and_patch_persisted() {
    let f = Fixture::new();
    let defaults = json!({"config":{"enabled":true,"threshold_percent":90}});
    assert_eq!(f.service.quota_automation_get().unwrap(), defaults);
    assert!(f
        .service
        .quota_automation_set(&f.admin, json!({"config":{"threshold_percent":0}}))
        .is_err());
    f.service
        .quota_automation_set(&f.admin, json!({"config":{"enabled":false}}))
        .unwrap();
    f.service
        .quota_automation_set(&f.admin, json!({"config":{"threshold_percent":93}}))
        .unwrap();
    assert_eq!(
        f.restart().quota_automation_get().unwrap(),
        json!({"config":{"enabled":false,"threshold_percent":93}})
    );
    f.shutdown().await;
}
