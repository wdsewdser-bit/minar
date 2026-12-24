//! Durable, account-level subscription readings for user runs.
use super::*;
use harness_types::is_claude_kind;

const STARTED: &str = "run.quota.started";
const MAX_AGE_MS: i64 = 60_000;
const WINDOWS: &[&str] = &["five_hour", "seven_day", "seven_day_sonnet", "seven_day_opus", "seven_day_oauth_apps"];

const ENABLED_SQL: &str = "SELECT COALESCE((SELECT json_extract(body_json,'$.features.enable_turn_quota')
    FROM config_entry WHERE scope='machine' AND owner_id='default'), 1)
    AND COALESCE((SELECT json_extract(features_json,'$.enable_turn_quota')
    FROM session WHERE id=?1), 1)";

/// The machine switch applies to existing sessions too; a session may also opt out.
pub(crate) fn enabled(store: &Store, sid: Option<&str>) -> bool {
    if harness_providers::claude_bridge::claude_api_key_mode() {
        return false;
    }
    enabled_db(store, sid)
}

/// Switch state only; the official ChatGPT channel does not depend on Claude's key mode.
fn enabled_db(store: &Store, sid: Option<&str>) -> bool {
    store.read_with(|c| Ok(c.query_row(ENABLED_SQL, [sid], |r| r.get(0))?)).unwrap_or(false)
}

const REFRESH_TIMEOUT: Duration = Duration::from_secs(3);

/// Return the cached quota; if its newest observation is older than MAX_AGE_MS,
/// run one bounded refresh first. A failed or timed-out refresh keeps the stale cache.
async fn fresh_quota<G, F, Fut>(
    get: G,
    refresh: F,
    timeout: Duration,
) -> Option<harness_providers::chatgpt::quota::QuotaSnapshot>
where
    G: Fn() -> Option<harness_providers::chatgpt::quota::QuotaSnapshot>,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let fresh = |q: &Option<harness_providers::chatgpt::quota::QuotaSnapshot>| {
        q.as_ref().and_then(|q| q.observed_at_ms).is_some_and(|t| auth::now_ms().saturating_sub(t) <= MAX_AGE_MS)
    };
    let q = get();
    if fresh(&q) {
        return q;
    }
    let _ = tokio::time::timeout(timeout, refresh()).await;
    get()
}

/// Map the official ChatGPT (Codex) windows onto the shared window ids.
fn chatgpt_raw(q: &harness_providers::chatgpt::quota::QuotaSnapshot) -> Value {
    let windows: Vec<_> = q.windows.iter().filter(|w| w.limit_id == "codex").filter_map(|w| {
        let id = match w.window_minutes { 300 => "five_hour", 10080 => "seven_day", _ => return None };
        Some(json!({"id":id,"used_percent":w.used_percent,"reset_at_ms":w.reset_at_ms,"observed_at_ms":w.observed_at_ms}))
    }).collect();
    json!({"stale":false,"windows":windows})
}

/// End reading: only the account that started the run is comparable. A switch
/// (or an unknown account) yields an unavailable end instead of a fake delta.
fn chatgpt_end(
    q: Option<&harness_providers::chatgpt::quota::QuotaSnapshot>,
    start_key: Option<&str>,
    current_key: Option<&str>,
    started_at: i64,
) -> Value {
    match (q, start_key) {
        (Some(q), Some(k)) if current_key == Some(k) => snapshot(&chatgpt_raw(q), started_at + 1, true),
        _ => snapshot(&Value::Null, auth::now_ms(), true),
    }
}

fn snapshot(raw: &Value, boundary_ms: i64, fresh: bool) -> Value {
    let now = auth::now_ms();
    let windows: Vec<_> = WINDOWS
        .iter()
        .filter_map(|id| {
            let w = raw["windows"].as_array()?.iter().find(|w| w["id"].as_str() == Some(*id))?;
            let used = w["used_percent"].as_f64().filter(|p| (0.0..=100.0).contains(p))?;
            let observed = w["observed_at_ms"].as_i64();
            let reset = w["reset_at_ms"].as_i64();
            let valid = raw["stale"] == false
                && observed.is_some_and(|t| {
                    if fresh {
                        (boundary_ms..=now).contains(&t)
                    } else {
                        (boundary_ms.saturating_sub(MAX_AGE_MS)..=boundary_ms).contains(&t)
                    }
                })
                && reset.is_none_or(|t| t > if fresh { now } else { boundary_ms });
            Some(json!({"id":id,"used_percent":used,"reset_at_ms":reset,"observed_at_ms":observed,
            "status":if valid {"ok"} else {"stale"}}))
        })
        .collect();
    let status = if windows.iter().any(|w| w["status"] == "ok") {
        "ok"
    } else if windows.is_empty() {
        "unavailable"
    } else {
        "stale"
    };
    json!({"boundary_at_ms":boundary_ms,"status":status,"windows":windows})
}

fn comparison(start: &Value, end: &Value) -> Value {
    let windows: Vec<_> = WINDOWS
        .iter()
        .filter_map(|id| {
            let lookup = |sample: &Value| {
                sample["windows"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|w| w["id"].as_str() == Some(*id))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            let before = lookup(start);
            let after = lookup(end);
            if before.is_null() && after.is_null() {
                return None;
            }
            let (mut status, mut delta) = ("unavailable", None);
            if before["status"] == "stale" || after["status"] == "stale" {
                status = "stale";
            } else if let (Some(a), Some(b)) = (before["used_percent"].as_f64(), after["used_percent"].as_f64()) {
                let resets = (before["reset_at_ms"].as_i64(), after["reset_at_ms"].as_i64());
                // 两次读数的重置时间可能有毫秒级抖动 / Reset timestamps jitter by milliseconds between samples.
                if b < a || matches!(resets, (Some(x), Some(y)) if x.abs_diff(y) >= 1_000) {
                    status = "reset";
                } else if matches!(resets, (Some(_), Some(_))) {
                    status = "ok";
                    delta = Some(b - a);
                } else {
                    status = "reset_unknown";
                }
            }
            Some(json!({"id":id,"status":status,"delta_percent":delta,"start":before,"end":after}))
        })
        .collect();
    json!({"end":end,"windows":windows})
}

pub(super) fn on_turn_start(registry: &ProviderRegistry, sid: &str, run: &str, events: &[PersistentEvent]) {
    let kind_of = |ev: &PersistentEvent| match ev {
        PersistentEvent::RunStarted { backend, .. } => registry.get_provider(backend).map(|p| p.kind.clone()),
        _ => None,
    };
    if events.iter().filter_map(kind_of).any(|k| k == "chatgpt") {
        if registry.store().is_some_and(|s| enabled_db(&s, Some(sid))) {
            // Never block the turn: a stale cache is refreshed (bounded) off-thread.
            let (reg, sid, run) = (registry.chatgpt.clone(), sid.to_owned(), run.to_owned());
            let dispatcher = registry.dispatcher.clone();
            let key = reg.current_account_key();
            tokio::spawn(async move {
                let q = match key.clone() {
                    Some(k) => {
                        fresh_quota(
                            || reg.quota_snapshot_for_key(&k),
                            || {
                                let (reg, k) = (reg.clone(), k.clone());
                                async move { reg.refresh_usage_for_key(&k).await }
                            },
                            REFRESH_TIMEOUT,
                        )
                        .await
                    }
                    None => None,
                };
                let at = auth::now_ms();
                let mut start = snapshot(&q.map(|q| chatgpt_raw(&q)).unwrap_or_default(), at, false);
                start["source"] = json!("chatgpt");
                start["account_key"] = json!(key);
                append_observed_event(&dispatcher, &sid, STARTED, Some(&run), start, None, at);
            });
        }
        return;
    }
    if !events.iter().filter_map(kind_of).any(|k| is_claude_kind(&k)) {
        return;
    }
    if !registry.store().is_some_and(|s| enabled(&s, Some(sid))) {
        return;
    }
    record_start(&registry.dispatcher, sid, run, registry.claude_bridge().as_deref());
}

/// A run initially routed elsewhere may fall back to Claude before using its subscription.
pub(super) async fn on_claude_route(
    dispatcher: &Dispatcher,
    store: &Store,
    sid: &str,
    run: &str,
    bridge: &ClaudeBridge,
) {
    if enabled(store, Some(sid)) && load_start(store, sid, run).is_none() {
        let start = snapshot(&bridge.cached_usage(), auth::now_ms(), false);
        persistence::observe_stream_event(dispatcher, sid, STARTED, run, start).await;
    }
}

fn record_start(dispatcher: &Dispatcher, sid: &str, run: &str, bridge: Option<&ClaudeBridge>) {
    let at = auth::now_ms();
    let raw = bridge.map(ClaudeBridge::cached_usage).unwrap_or_default();
    append_observed_event(dispatcher, sid, STARTED, Some(run), snapshot(&raw, at, false), None, at);
}

fn load_start(store: &Store, sid: &str, run: &str) -> Option<Value> {
    let raw: String = store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT payload_json FROM event WHERE stream_id=?1 AND run_id=?2 AND type=?3 ORDER BY seq DESC LIMIT 1",
                (sid, run, STARTED),
                |row| row.get(0),
            )?)
        })
        .ok()?;
    serde_json::from_str(&raw).ok()
}

pub(super) struct EndSample {
    start: Value,
    sampled: tokio::task::JoinHandle<Value>,
}

pub(super) fn request_end_sample(
    registry: &ProviderRegistry,
    store: &Store,
    sid: &str,
    run: &str,
) -> Option<EndSample> {
    if !enabled_db(store, Some(sid)) {
        return None;
    }
    let start = load_start(store, sid, run)?;
    if start["source"] == "chatgpt" {
        let key = start["account_key"].as_str().map(str::to_owned);
        let cur = registry.chatgpt.current_account_key();
        let q = key.as_deref().and_then(|k| registry.chatgpt.quota_snapshot_for_key(k));
        let at = start["boundary_at_ms"].as_i64().unwrap_or(0);
        let end = chatgpt_end(q.as_ref(), key.as_deref(), cur.as_deref(), at);
        return Some(EndSample { start, sampled: tokio::spawn(async move { end }) });
    }
    if !enabled(store, Some(sid)) {
        return None;
    }
    let bridge = registry.claude_bridge();
    let sid = sid.to_owned();
    let run = run.to_owned();
    let started_at = start["boundary_at_ms"].as_i64();
    let sampled = tokio::spawn(async move {
        // Stopping a run finishes it here before the bridge has handled the interrupt.
        // Sampling earlier would miss the run's result frame or predate its boundary.
        if let Some(b) = &bridge {
            b.turn_settled(&sid, &run).await;
        }
        let at = auth::now_ms();
        let raw = match bridge {
            Some(b) => b.sample_turn_quota(&sid, &run).await.unwrap_or_default(),
            None => Value::Null,
        };
        end_snapshot(&raw, &run, started_at, at)
    });
    Some(EndSample { start, sampled })
}

fn end_snapshot(raw: &Value, run: &str, started_at: Option<i64>, requested_at: i64) -> Value {
    // The bridge captures the final result frame before Rust finishes the run.
    // Accept only a boundary from this run, and never use the account cache as its end.
    let boundary = raw["boundary_at_ms"].as_i64().filter(|&at| {
        raw["run_id"].as_str() == Some(run) && started_at.is_some_and(|start| (start..=requested_at).contains(&at))
    });
    match boundary {
        Some(at) => snapshot(raw, at, true),
        None => snapshot(&Value::Null, requested_at, true),
    }
}

impl EndSample {
    pub(super) fn persist(self, store: Store, sid: String, run: String) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let end = self.sampled.await.unwrap_or_else(|_| snapshot(&Value::Null, auth::now_ms(), true));
            let data = comparison(&self.start, &end).to_string();
            let at = auth::now_ms();
            if let Err(error) = store.write_with(move |tx, _| {
                let enabled: bool = tx.query_row(ENABLED_SQL, [&sid], |r| r.get(0))?;
                if enabled {
                    tx.execute(
                        "INSERT OR IGNORE INTO run_quota_end(session_id,run_id,sampled_at_ms,data_json)
                        SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1)",
                        (&sid, &run, at, &data),
                    )?;
                }
                Ok(())
            }) {
                eprintln!("turn quota persistence failed: {error}");
            }
        })
    }
}

#[cfg(test)]
fn load_end(store: &Store, sid: &str, run: &str) -> Option<Value> {
    let raw: String = store
        .read_with(|c| {
            Ok(c.query_row("SELECT data_json FROM run_quota_end WHERE session_id=?1 AND run_id=?2", (sid, run), |r| {
                r.get(0)
            })?)
        })
        .ok()?;
    serde_json::from_str(&raw).ok()
}

/// usage.get already polls around run.finished; carry only the recent side-table rows
/// for clients that saw a terminal event before its independent sample completed.
pub(super) fn recent(store: &Store, sid: &str) -> Option<Value> {
    if !enabled_db(store, Some(sid)) {
        return None;
    }
    let now = auth::now_ms();
    store
        .read_with(|c| {
            let pending: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM event f WHERE f.stream_id=?1
            AND f.type='run.finished' AND f.at_ms>=?2
            AND EXISTS(SELECT 1 FROM event b WHERE b.stream_id=f.stream_id AND b.run_id=f.run_id AND b.type=?3)
            AND NOT EXISTS(SELECT 1 FROM run_quota_end q WHERE q.session_id=f.stream_id AND q.run_id=f.run_id))",
                (sid, now - 3_000, STARTED),
                |r| r.get(0),
            )?;
            let mut q = c.prepare(
                "SELECT run_id,data_json FROM run_quota_end
            WHERE session_id=?1 AND sampled_at_ms>=?2 ORDER BY sampled_at_ms DESC LIMIT 32",
            )?;
            let mut rows = q.query((sid, now - 30_000))?;
            let mut readings = serde_json::Map::new();
            while let Some(row) = rows.next()? {
                let raw: String = row.get(1)?;
                if let Ok(value) = serde_json::from_str(&raw) {
                    readings.insert(row.get(0)?, value);
                }
            }
            Ok(json!({"session_id":sid,"pending":pending,"readings":readings}))
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn chatgpt_start_refreshes_only_stale_cache_and_failure_is_stale() {
        use harness_providers::chatgpt::quota::QuotaSnapshot;
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };
        let cache = |age: i64| {
            let mut q = QuotaSnapshot::default();
            q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":5,"limit_window_seconds":18000,"reset_at":auth::now_ms()/1000+3600}}}), auth::now_ms() - age);
            Arc::new(Mutex::new(q))
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let run = |cell: Arc<Mutex<QuotaSnapshot>>, succeed: bool, calls: Arc<AtomicUsize>| async move {
            let c = cell.clone();
            fresh_quota(move || Some(c.lock().unwrap().clone()), || { let cell = cell.clone(); async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if succeed { cell.lock().unwrap().observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":6,"limit_window_seconds":18000,"reset_at":auth::now_ms()/1000+3600}}}), auth::now_ms()); }
                else { std::future::pending::<()>().await }
            } }, Duration::from_millis(50)).await
        };
        run(cache(1_000), true, calls.clone()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0, "fresh cache must not refresh");
        let q = run(cache(120_000), true, calls.clone()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(snapshot(&chatgpt_raw(&q), auth::now_ms(), false)["status"], "ok");
        let q = run(cache(120_000), false, calls.clone()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(snapshot(&chatgpt_raw(&q), auth::now_ms(), false)["status"], "stale");
    }

    #[test]
    fn chatgpt_turn_quota_maps_windows_and_rejects_account_switch() {
        use harness_providers::chatgpt::quota::QuotaSnapshot;
        let now = auth::now_ms();
        let usage = |used: f64| {
            let mut q = QuotaSnapshot::default();
            q.observe_usage(&json!({"rate_limit":{
                "primary_window":{"used_percent":used,"limit_window_seconds":18000,"reset_at":(now/1000)+3600},
                "secondary_window":{"used_percent":used+1.0,"limit_window_seconds":604800,"reset_at":(now/1000)+86400}}}), now - 10);
            q
        };
        let start = snapshot(&chatgpt_raw(&usage(10.0)), now, false);
        assert_eq!(start["status"], "ok");
        assert_eq!(start["windows"].as_array().unwrap().len(), 2);
        let end = chatgpt_end(Some(&usage(13.0)), Some("a"), Some("a"), now - 100);
        let cmp = comparison(&start, &end);
        assert_eq!(cmp["windows"][0]["id"], "five_hour");
        assert_eq!(cmp["windows"][0]["delta_percent"], 3.0);
        let switched = chatgpt_end(Some(&usage(13.0)), Some("a"), Some("b"), now - 100);
        let cmp = comparison(&start, &switched);
        assert_eq!(switched["status"], "unavailable");
        assert!(cmp["windows"][0]["delta_percent"].is_null());
    }

    #[test]
    fn compares_only_fresh_readings_from_the_same_window() {
        let now = auth::now_ms();
        let reading = |id, percent, reset, observed| json!({"id":id,"used_percent":percent,"reset_at_ms":reset,"observed_at_ms":observed});
        let start = snapshot(
            &json!({"stale":false,"windows":[
                reading("five_hour", 12, Some(now+1_000), now),
                reading("seven_day", 13, Some(now+1_000), now),
                reading("seven_day_sonnet", 14, Some(now+1_000), now),
                reading("seven_day_opus", 15, Some(now+1_000), now-MAX_AGE_MS-1),
                reading("seven_day_oauth_apps", 16, None, now),
                reading("private", 17, None, now),
            ]}),
            now,
            false,
        );
        let end = snapshot(
            &json!({"stale":false,"windows":[
                reading("five_hour", 15, Some(now+1_000), now),
                reading("seven_day", 15, Some(now+2_000), now),
                reading("seven_day_sonnet", 13, Some(now+1_000), now),
                reading("seven_day_opus", 16, Some(now+1_000), now),
                reading("seven_day_oauth_apps", 16, None, now),
            ]}),
            now,
            true,
        );
        let result = comparison(&start, &end);
        let windows = result["windows"].as_array().unwrap();
        assert_eq!(windows.len(), 5);
        assert_eq!(windows[0]["delta_percent"], 3.0);
        for (w, status) in windows[1..].iter().zip(["reset", "reset", "stale", "reset_unknown"]) {
            assert_eq!(w["status"], status);
            assert!(w["delta_percent"].is_null());
        }
        assert_eq!(comparison(&start, &Value::Null)["windows"][0]["status"], "unavailable");
        assert_eq!(
            snapshot(&json!({"stale":false,"windows":[reading("five_hour", 12, None, now-1)]}), now, true)["status"],
            "stale"
        );
        assert_eq!(
            snapshot(&json!({"stale":false,"windows":[reading("five_hour", 12, Some(now), now)]}), now, false)
                ["status"],
            "stale"
        );
    }

    #[test]
    fn millisecond_reset_jitter_is_not_a_reset() {
        let now = auth::now_ms();
        let sample = |percent, reset, end| {
            snapshot(
                &json!({"stale":false,"windows":[
            {"id":"five_hour","used_percent":percent,"reset_at_ms":reset,"observed_at_ms":now}]}),
                now,
                end,
            )
        };
        let result = comparison(&sample(53, now + 30_000, false), &sample(66, now + 30_089, true));
        assert_eq!(result["windows"][0]["status"], "ok");
        assert_eq!(result["windows"][0]["delta_percent"], 13.0);
    }

    #[test]
    fn results_are_checked_against_their_own_frame_not_the_later_finish_request() {
        let now = auth::now_ms();
        let mut raw = json!({"run_id":"mine","boundary_at_ms":now-400,"stale":false,
            "windows":[{"id":"five_hour","used_percent":15,"observed_at_ms":now-200,"reset_at_ms":now+30_000}]});
        let end = end_snapshot(&raw, "mine", Some(now - 1_000), now);
        assert_eq!(end["boundary_at_ms"], now - 400);
        assert_eq!(end["windows"][0]["status"], "ok");
        for value in [
            end_snapshot(&raw, "another", Some(now - 1_000), now),
            end_snapshot(&raw, "mine", Some(now - 300), now),
            end_snapshot(&raw, "mine", Some(now - 1_000), now - 500),
        ] {
            assert_eq!(value["status"], "unavailable");
        }
        raw["windows"][0]["observed_at_ms"] = json!(now - 401);
        assert_eq!(end_snapshot(&raw, "mine", Some(now - 1_000), now)["status"], "stale");
    }

    #[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
    async fn records_runs_and_leaves_next_turn_unblocked() {
        use super::super::w11_review_tests::{command, Fixture};

        let f = Fixture::new();
        let script = f._dir.path().join("quota-bridge.mjs");
        std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
const usage = percent => ({ stale:false, observed_at_ms:Date.now(), windows:[{
  id:'five_hour', used_percent:percent, reset_at_ms:Date.parse('2099-01-01T00:00:00Z'),
  observed_at_ms:Date.now(), source:'claude:usage',
}] });
let phase = 0, pending, run;
const samples = new Map();
const finish = (failed = false) => {
  if (run) samples.set(run, { run_id:run, boundary_at_ms:Date.now(), ...usage(phase === 1 ? 15 : 16) });
  if (!failed) emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'quota',uuid:'assistant-'+phase,message:{content:[{type:'text',text:'ok'}]}}});
  emit({type:'event',event:'turn_completed',data:{session_id:'quota',is_error:failed,result:failed?'fake request failed':undefined}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
};
readline.createInterface({input:process.stdin}).on('line', line => {
  const req = JSON.parse(line), p = req.params ?? {};
  const reply = result => emit({type:'response',id:req.id,ok:true,result});
  if (req.op === 'initialize') {
    emit({type:'event',event:'quota',data:usage(12)});
    return reply({state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}});
  }
  if (req.op === 'usage') {
    if (!p.fresh) return reply(usage(99));
    const sample = samples.get(p.run_id);
    if (phase === 1 && sample) { pending = () => reply(sample); return; }
    return reply(sample ?? {stale:true, windows:[]});
  }
  if (req.op === 'send_turn' && p.poll_quota && p.prompt.includes('quota-failure')) {
    emit({type:'response',id:req.id,ok:false,error:{code:'BRIDGE_ERROR',message:'fake send failure'}});
    return;
  }
  reply({accepted:true});
  // Like the SDK, acknowledge the interrupt well before the final result frame.
  if (req.op === 'interrupt') return setTimeout(finish, 300, true);
  if (req.op !== 'send_turn') return;
  phase++;
  run = p.quota_run_id;
  if (phase === 2) {
    pending?.();
    emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'quota',uuid:'cancel-me',message:{content:[{type:'text',text:'waiting to cancel'}]}}});
    return;
  }
  if (p.prompt.includes('quota-disabled') && p.poll_quota !== false) throw Error('disabled run must not request background polling');
  finish();
});
"#).unwrap();
        let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
            bridge_script: Some(script),
            auto_strip_tail_on_idle: false,
            ..Default::default()
        }));
        bridge.startup_self_check().await;
        f.service.registry.set_claude_bridge(bridge.clone());
        f.service.registry.register(ProviderEntry {
            id: "claude-fixture".into(),
            kind: "claude-bridge".into(),
            base_url: "cli://fixture".into(),
            models: vec!["claude-haiku-5-5".into()],
            has_key: true,
            provider: None,
        });
        let sid = f
            .service
            .session_create(
                &f.admin,
                command(
                    "quota-session",
                    json!({
                        "workspace_id":"isolated", "explicit_model":"claude-fixture/claude-haiku-5-5",
                        "thinking":"low", "features_override":{"enable_prefetch":false}
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let send = |id: &str| {
            command(id, json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]}))
        };
        let wait = |kind, count| {
            let (f, sid) = (&f, &sid);
            tokio::time::timeout(Duration::from_secs(8), async move {
                loop {
                    let events = f.events(sid, kind);
                    if events.len() >= count {
                        break events;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        f.service.turn_send(&f.admin, send("quota-first")).await.unwrap();
        let first = wait("run.finished", 1).await.unwrap();
        assert_eq!(first[0]["status"], "succeeded");
        let first_run = first[0]["run_id"].as_str().unwrap();
        assert!(
            load_end(&f.service.store, &sid, first_run).is_none(),
            "fresh result is deliberately held until next turn starts"
        );
        assert_eq!(recent(&f.service.store, &sid).unwrap()["pending"], true);
        f.service.turn_send(&f.admin, send("quota-cancel")).await.unwrap();
        let starts = wait("run.started", 2).await.unwrap();
        let wait_quota = |run| {
            let (store, sid) = (&f.service.store, &sid);
            tokio::time::timeout(Duration::from_secs(5), async move {
                loop {
                    if let Some(value) = load_end(store, sid, run) {
                        break value;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        let quota = wait_quota(first_run).await.unwrap();
        assert_eq!(quota["windows"][0]["delta_percent"], 3.0, "{quota}");
        assert_eq!(recent(&f.service.store, &sid).unwrap()["readings"][first_run], quota);
        let mut replay = json!({"type":"run.finished","stream_id":sid,"run_id":first_run,"data":{}});
        f.service.dispatcher.project_event(&mut replay).unwrap();
        assert_eq!(replay["data"]["quota_reading"], quota);
        f.service
            .turn_interrupt(
                &f.admin,
                command(
                    "quota-interrupt",
                    json!({
                        "session_id":sid, "run_id":starts[1]["run_id"], "reason":"user_stop"
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(wait("run.finished", 2).await.unwrap()[1]["status"], "cancelled");
        let cancelled_run = starts[1]["run_id"].as_str().unwrap();
        let cancelled = wait_quota(cancelled_run).await.unwrap();
        assert_eq!(cancelled["windows"][0]["end"]["used_percent"], 16.0, "{cancelled}");
        f.service.turn_send(&f.admin, send("quota-failure")).await.unwrap();
        let failed = wait("run.finished", 3).await.unwrap();
        assert_eq!(failed[2]["status"], "failed");
        let failed_quota = wait_quota(failed[2]["run_id"].as_str().unwrap()).await.unwrap();
        assert_eq!(failed_quota["end"]["status"], "unavailable");
        assert_eq!(failed_quota["windows"][0]["start"]["used_percent"], 16.0);
        assert!(failed_quota["windows"][0]["delta_percent"].is_null());
        f.service
            .features_set(
                &f.admin,
                command(
                    "quota-disable",
                    json!({
                        "scope":"machine", "patch":{"enable_turn_quota":false}
                    }),
                ),
            )
            .await
            .unwrap();
        f.service.turn_send(&f.admin, send("quota-disabled")).await.unwrap();
        let disabled = wait("run.finished", 4).await.unwrap();
        assert_eq!(disabled[3]["status"], "succeeded");
        assert_eq!(f.events(&sid, STARTED).len(), 3);
        assert!(load_end(&f.service.store, &sid, disabled[3]["run_id"].as_str().unwrap()).is_none());
        assert!(recent(&f.service.store, &sid).is_none());
        bridge.shutdown(Duration::from_millis(100)).await;
    }
}
