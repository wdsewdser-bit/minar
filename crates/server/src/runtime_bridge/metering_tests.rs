use super::w11_review_tests::{command, Fixture};
use super::*;
use harness_types::{NativeItem, TokenUsage};

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_every_round_has_usage_and_terminal_run() {
    let f = Fixture::new();
    let sid = f.create();
    for i in 0..3 {
        let mut events = vec![ModelEvent::TextDelta { text: "metered".into() }];
        if i < 2 {
            events.push(ModelEvent::NativeItemCaptured {
                item: NativeItem {
                    backend: "test".into(),
                    kind: "actual_model".into(),
                    payload: json!({"model":"actual-haiku"}),
                },
            });
            events.push(ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 11,
                    output_tokens: 7,
                    cache_read_tokens: 101,
                    cache_write_tokens: 30,
                    cache_write_known: true,
                    cache_write_5m_tokens: Some(10),
                    cache_write_1h_tokens: Some(20),
                    reasoning_tokens: Some(3),
                    ..Default::default()
                },
            });
        }
        f.model.scripts.lock().unwrap().push_back(events);
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("meter-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
    f.service.store.read_with(|c| {
        assert_eq!(c.query_row("SELECT count(*) FROM run WHERE session_id=?1 AND state='succeeded' AND ended_at_ms IS NOT NULL",[&sid],|r|r.get::<_,i64>(0))?,3);
        assert_eq!(c.query_row("SELECT count(*) FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=?1 AND u.purpose='main'",[&sid],|r|r.get::<_,i64>(0))?,3);
        let mut q=c.prepare("SELECT model_id,input_uncached,output_total,cache_read,cache_write_total,cache_write_5m,cache_write_1h,reasoning_output_subset FROM usage WHERE source='reported'")?;
        let rows=q.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?,r.get::<_,i64>(5)?,r.get::<_,i64>(6)?,r.get::<_,i64>(7)?)))?;
        let rows=rows.collect::<std::result::Result<Vec<_>,_>>()?;
        assert_eq!(rows,vec![("actual-haiku".into(),11,7,101,30,10,20,3);2]);
        assert_eq!(c.query_row("SELECT count(*) FROM usage WHERE source='unknown' AND input_uncached IS NULL AND cache_write_total IS NULL",[],|r|r.get::<_,i64>(0))?,1);
        Ok(())
    }).unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_run_persists_partial_usage_without_a_context_sample() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::PartialUsage {
        usage: TokenUsage { input_tokens: 30, output_tokens: 12, ..Default::default() },
    }]);
    *f.model.failure_after_script.lock().unwrap() =
        Some(ProviderError::Transport { message: "mock bridge timeout".into(), retryable: false });
    f.service
        .turn_send(
            &f.admin,
            command(
                "partial-meter",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (state, source, input, output, partial) = f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT r.state,u.source,u.input_uncached,u.output_total,json_extract(u.native_json,'$.partial') FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=?1", [&sid],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, bool>(4)?)),
    )?)).unwrap();
    assert_eq!((state.as_str(), source.as_str(), input, output, partial), ("failed", "reported", 30, 12, true));
    assert!(!f.events(&sid, "context.usage").iter().any(|e| e["source"] == "reported_canonical"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_usage_replaces_one_row_and_survives_cancellation() {
    for cancel in [false, true] {
        let f = Fixture::new();
        let sid = f.create();
        let gate = Arc::new(tokio::sync::Notify::new());
        *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
        let usage = |input_tokens, output_tokens| TokenUsage { input_tokens, output_tokens, ..Default::default() };
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::PartialUsage { usage: usage(10, 3) },
            ModelEvent::PartialUsage { usage: usage(30, 12) },
            // Use a smaller authoritative value to catch max() as well as summation.
            ModelEvent::Usage { usage: usage(25, 10) },
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    "live-meter",
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]}),
                ),
            )
            .await
            .unwrap();
        let snapshots = async |count| {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let events = f.events(&sid, "usage.recorded");
                    if events.len() >= count {
                        break events;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap()
        };
        let ledger = || {
            f.service.store.read_with(|c| Ok(c.query_row(
            "SELECT count(*) OVER (),input_uncached,output_total,COALESCE(json_extract(native_json,'$.partial'),0) FROM usage WHERE purpose='main'", [],
            |r| Ok((r.get::<_, u64>(0)?,r.get::<_, u64>(1)?,r.get::<_, u64>(2)?,r.get::<_, bool>(3)?)),
        )?)).unwrap()
        };
        let first = snapshots(1).await;
        assert_eq!(first[0]["normalized"]["in"], 10);
        assert_eq!(first[0]["normalized"]["partial"], true);
        assert_eq!(ledger(), (1, 10, 3, true));
        gate.notify_one();
        let second = snapshots(2).await;
        assert_eq!(second[1]["normalized"]["in"], 30);
        assert_eq!(second[1]["usage_id"], first[0]["usage_id"]);
        assert_eq!(second[1]["request_key"], first[0]["request_key"]);
        assert_eq!(ledger(), (1, 30, 12, true));
        assert!(f.events(&sid, "run.finished").is_empty());
        if cancel {
            f.service
                .turn_interrupt(
                    &f.admin,
                    command("interrupt-live-meter", json!({"session_id":sid,"run_id":first[0]["run_id"]})),
                )
                .await
                .unwrap();
        } else {
            gate.notify_one();
            let final_events = snapshots(3).await;
            assert_eq!(final_events[2]["normalized"]["partial"], false);
            assert_eq!(final_events[2]["normalized"]["in"], 25);
            assert_eq!(final_events[2]["usage_id"], first[0]["usage_id"]);
            assert_eq!(ledger(), (1, 25, 10, false));
            assert!(f.events(&sid, "run.finished").is_empty());
            gate.notify_one();
        }
        let finished = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(event) = f.events(&sid, "run.finished").into_iter().next() {
                    break event;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(finished["status"], if cancel { "cancelled" } else { "succeeded" });
        assert_eq!(f.events(&sid, "usage.recorded").len(), if cancel { 2 } else { 3 });
        assert_eq!(ledger(), if cancel { (1, 30, 12, true) } else { (1, 25, 10, false) });
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_assistant_usage_updates_live_context_without_extra_metering() {
    let f = Fixture::new();
    let sid = f.create();
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());

    let assistant = |id, input, read, write, output| {
        json!({
            "type":"assistant", "message":{"id":id,"usage":{
                "input_tokens":input,"cache_read_input_tokens":read,
                "cache_creation_input_tokens":write,"output_tokens":output
            }}
        })
    };
    let first = assistant("msg_1", 10, 20, 30, 1);
    let mut parser = harness_providers::ClaudeStreamParser::new();
    let mut script = Vec::new();
    for data in [
        first.clone(),
        first,
        assistant("msg_2", 11, 60, 9, 7),
        json!({"type":"result","usage":{
            "input_tokens":21,"cache_read_input_tokens":80,
            "cache_creation_input_tokens":39,"output_tokens":8
        }}),
    ] {
        let line = json!({"type":"event","event":"stream_message","data":data}).to_string();
        for event in parser.feed_line(&line) {
            match event.unwrap() {
                // This API fixture gates observable events and appends its own Finished.
                // Native cache and response identity signals have no context or metering
                // event to release this fixture's gate.
                BackendEvent::Model(ModelEvent::Finished { .. } | ModelEvent::RequestCacheUsage { .. }) => (),
                BackendEvent::Model(ModelEvent::NativeItemCaptured { item })
                    if item.backend == "claude-bridge" && item.kind == "response_observation" =>
                {
                    ()
                }
                BackendEvent::Model(event) => script.push(event),
                event => panic!("unexpected bridge event: {event:?}"),
            }
        }
    }
    assert!(matches!(script.first(), Some(ModelEvent::ContextSnapshot { input_tokens: 60 })));
    assert_eq!(script.iter().filter(|event| matches!(event, ModelEvent::Usage { .. })).count(), 1);
    f.model.scripts.lock().unwrap().push_back(script);
    f.service
        .turn_send(
            &f.admin,
            command(
                "claude-context",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]
                }),
            ),
        )
        .await
        .unwrap();

    let (fixture, session_id) = (&f, sid.as_str());
    let wait_for_events = |kind, count| async move {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let events = fixture.events(session_id, kind);
                if events.len() >= count {
                    break events;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("waiting for {kind} #{count}"))
    };
    // Release the next stream item only after the current item's durable event is visible.
    for (kind, count) in [("context.usage", 1), ("usage.recorded", 1), ("context.usage", 2), ("usage.recorded", 2)] {
        let samples = wait_for_events(kind, count).await;
        assert!(f.events(&sid, "run.finished").is_empty());
        if kind == "context.usage" {
            let tokens: Vec<_> = samples.iter().map(|e| e["context_tokens"].as_u64().unwrap()).collect();
            assert_eq!(tokens, [60, 80][..count]);
            assert!(samples.iter().all(|e| e["source"] == "reported_canonical"));
            assert_eq!(f.events(&sid, "usage.recorded").len(), count - 1);
        }
        gate.notify_one();
    }
    wait_for_events("usage.recorded", 3).await;
    gate.notify_one();
    wait_for_events("run.finished", 1).await;
    let usage_events = f.events(&sid, "usage.recorded");
    assert_eq!(usage_events.len(), 3); // Two existing partial checkpoints and the result.
    assert_eq!(usage_events[2]["normalized"]["partial"], false);
    let ledger = f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT count(*) OVER (),input_uncached,cache_read,cache_write_total,output_total FROM usage WHERE purpose='main'",
        [], |r| Ok((r.get::<_, u64>(0)?,r.get::<_, u64>(1)?,r.get::<_, u64>(2)?,r.get::<_, u64>(3)?,r.get::<_, u64>(4)?)),
    )?)).unwrap();
    assert_eq!(ledger, (1, 21, 80, 39, 8));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_claude_cache_keepalive_refreshes_during_a_single_long_step() {
    use harness_types::{Clock, ManualClock};

    const TTL_MS: i64 = 3_600_000;
    let clock = Arc::new(ManualClock::new(1_000));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    // A service restart leaves this session without an in-memory keeper or cached baseline.
    f.service.shutdown().await;
    let service = f.restart();
    let script = f._dir.path().join("claude-context.mjs");
    std::fs::write(
        &script,
        r#"
import { existsSync } from 'node:fs';
import { createInterface } from 'node:readline';
import { setTimeout } from 'node:timers/promises';
const emit = value => console.log(JSON.stringify(value));
const stream = data => emit({type:'event', event:'stream_message', data});
const assistant = (id, input, write, text) => stream({
    type:'assistant', message:{id, model:'claude-haiku-4-5-20251001',
        content:[{type:'text', text}], usage:{input_tokens:input, output_tokens:1,
            cache_read_input_tokens:0, cache_creation_input_tokens:write}}
});
const waitFor = async name => {
    const gate = new URL(name, import.meta.url);
    for (let i = 0; i < 500; i++) {
        if (existsSync(gate)) return;
        await setTimeout(20);
    }
    throw Error('gate not released: ' + name);
};
createInterface({input:process.stdin}).on('line', async line => {
    const req = JSON.parse(line);
    const reply = value => emit({type:'response', id:req.id, ok:true, result:value});
    if (req.op === 'initialize') {
        reply({state:'Idle', selfcheck:{sdk:{available:true}, cli:{available:false},
            preferred_transport:'sdk', warnings:[]}});
        return;
    }
    if (req.op === 'cache_keepalive') {
        reply({usage:{cache_read_input_tokens:5428, output_tokens:1}, max_output_tokens:4});
        return;
    }
    reply({accepted:true});
    if (req.op !== 'send_turn') return;
    await waitFor('./allow-start');
    stream({type:'stream_event', event:{type:'message_start', message:{id:'msg_1',
        model:'claude-haiku-4-5-20251001', usage:{input_tokens:3854,
            cache_read_input_tokens:0, cache_creation_input_tokens:2048}}}});
    await waitFor('./allow-assistant');
    assistant('msg_1', 3854, 2048, 'first');
    await waitFor('./allow-second');
    assistant('msg_1', 3854, 2048, 'first');
    assistant('msg_2', 8, 5428, 'second');
    await waitFor('./allow-result');
    stream({type:'result', usage:{input_tokens:3862, output_tokens:20,
        cache_read_input_tokens:0, cache_creation_input_tokens:7476}});
    emit({type:'event', event:'state_changed', data:{to:'Idle'}});
});
"#,
    )
    .unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let cache_status =
        || service.registry.cache_keepalive.status.lock().unwrap().get(&sid).cloned().unwrap_or_default();
    assert!(cache_status()["expires_at_ms"].is_null());
    service
        .turn_send(
            &f.admin,
            command(
                "native-claude-context",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]
                }),
            ),
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(30), async {
        while cache_status()["reason"] != "awaiting_baseline" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("cold keeper before first model request");
    clock.advance_ms(60_000);
    std::fs::write(f._dir.path().join("allow-start"), b"").unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while cache_status()["expires_at_ms"] != clock.now_ms() + TTL_MS {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first request establishes baseline before assistant or final usage");
    assert!(f.events(&sid, "usage.recorded").is_empty());
    std::fs::write(f._dir.path().join("allow-assistant"), b"").unwrap();

    let mut last_expiry = 0;
    for (index, gate) in ["allow-second", "allow-result"].into_iter().enumerate() {
        last_expiry = clock.now_ms() + TTL_MS;
        let usage_events = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let events = f.events(&sid, "usage.recorded");
                if events.len() > index && cache_status()["expires_at_ms"] == last_expiry {
                    break events;
                }
                assert!(f.events(&sid, "run.finished").is_empty(), "run ended before {gate}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(gate);
        assert_eq!(usage_events.len(), index + 1);
        assert_eq!(usage_events[index]["normalized"]["partial"], true);
        // The native wrapper publishes the sample before forwarding PartialUsage to the actor.
        let samples = f.events(&sid, "context.usage");
        let tokens: Vec<_> = samples.iter().map(|e| e["context_tokens"].as_u64().unwrap()).collect();
        assert_eq!(tokens, [5902, 5436][..=index]);
        assert!(samples.iter().all(|e| e["source"] == "reported_canonical"));
        assert!(f.events(&sid, "run.finished").is_empty());
        let status = cache_status();
        assert_eq!(status["reason"], "turn_running", "{status}");
        assert!(status["next_at_ms"].is_null());
        assert_eq!(status["count"], 0);
        // Step start is over a TTL ago before the second request. Finishing the turn
        // later must not treat the final aggregate Usage as a new request either.
        if index == 1 {
            // Simulate a background subagent still running when the main turn finishes.
            service.registry.cache_keepalive.subagents.lock().unwrap().insert(sid.clone(), 1);
        }
        clock.advance_ms(if index == 0 { TTL_MS + 60_000 } else { 120_000 });
        std::fs::write(f._dir.path().join(gate), b"").unwrap();
    }
    f.finalized(&sid).await;
    let usage_events = f.events(&sid, "usage.recorded");
    assert!(f.events(&sid, "context.usage").iter().all(|sample| sample["context_tokens"] != 11338));
    let status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = cache_status();
            if status["reason"] != "turn_running" {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("finished keeper status");
    assert_eq!(status["state"], "keeping_alive", "{status}");
    assert_eq!(status["background_active"], true);
    assert_eq!(status["max_idle_keepalives"], 1);
    assert_eq!(status["expires_at_ms"], last_expiry);
    assert_eq!(last_expiry - clock.now_ms(), TTL_MS - 120_000);
    assert!(status["next_at_ms"].as_i64().unwrap() > clock.now_ms());
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    for count in 1..=2 {
        let next_at = cache_status()["next_at_ms"].as_i64().unwrap();
        clock.advance_ms(next_at - clock.now_ms());
        tokio::time::timeout(Duration::from_secs(30), async {
            while cache_status()["count"] != count {
                tokio::time::sleep(Duration::from_millis(10)).await;
                // Wake the idle timer even if it was armed just after the clock jump.
                if clock.now_ms() < next_at + 5_000 {
                    clock.advance_ms(1_000);
                }
            }
        })
        .await
        .expect("background keeper probe");
    }
    let probes = f.events(&sid, "cache.keepalive");
    assert_eq!(probes.len(), 2);
    assert!(probes.iter().all(|probe| probe["hit"] == true));
    service.registry.cache_keepalive.subagents.lock().unwrap().remove(&sid);

    let usage = f.restart().usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(usage["context_usage"]["context_tokens"], 5436);
    assert_eq!(usage_events.len(), 3); // Two existing partial checkpoints and the result.
    assert_eq!(usage_events[2]["normalized"]["partial"], false);
    let ledger = f.service.store.read_with(|c| Ok(c.query_row(
        "SELECT count(*) OVER (),input_uncached,cache_read,cache_write_total,output_total FROM usage WHERE purpose='main'",
        [], |r| Ok((r.get::<_, u64>(0)?,r.get::<_, u64>(1)?,r.get::<_, u64>(2)?,r.get::<_, u64>(3)?,r.get::<_, u64>(4)?)),
    )?)).unwrap();
    assert_eq!(ledger, (1, 3862, 0, 7476, 20));
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_subagent_prefetch_are_separate_and_mirrors_not_billed() {
    let f = Fixture::new();
    let sid = f.create();
    for (call, trigger, kind) in
        [("child", "anti_slump", "subagent.completed"), ("prefetch", "prefetch", "subagent.failed")]
    {
        let p = json!({"call_id":"reused-tool-call-id","usage_request_key":call,"trigger":trigger,"tier":"low","provider":"claude-bridge","model":"haiku","duration_ms":5,"usage":TokenUsage{input_tokens:2,output_tokens:4,cache_write_tokens:12,cache_write_known:true,..Default::default()}});
        // Duplicate delivery and tool/outcome mirrors must not create extra cost rows.
        for _ in 0..2 {
            append_internal_event(&f.service.dispatcher, &sid, kind, None, p.clone(), None, auth::now_ms()).unwrap();
        }
        append_internal_event(&f.service.dispatcher, &sid, "tool.state", None, p.clone(), None, auth::now_ms())
            .unwrap();
        append_internal_event(&f.service.dispatcher, &sid, "prefetch.outcome", None, p, None, auth::now_ms()).unwrap();
    }
    f.service.store.read_with(|c| {
        let mut q=c.prepare("SELECT purpose,count(*),sum(input_uncached),sum(cache_write_total),cache_write_5m,cache_write_1h FROM usage GROUP BY purpose ORDER BY purpose")?;
        let rows=q.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,Option<i64>>(4)?,r.get::<_,Option<i64>>(5)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
        assert_eq!(rows,vec![("prefetch".into(),1,2,12,None,None),("subagent".into(),1,2,12,None,None)]);
        assert_eq!(c.query_row("SELECT count(*) FROM run WHERE ended_at_ms IS NOT NULL",[],|r|r.get::<_,i64>(0))?,2);
        Ok(())
    }).unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_dropped_request_keeps_partial_usage_idempotently() {
    let f = Fixture::new();
    let sid = f.create();
    let request = PreparedRequest {
        session_id: SessionId::new(&sid),
        run_id: RunId::new("cancelled-request"),
        step_id: StepId::new("step-1"),
        provider_id: ProviderId::new("test"),
        model_id: "haiku".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: QuotaBucketId::new("test"),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!({}),
        max_output_tokens: 32,
    };
    {
        let mut meter =
            harness_store::metering::RequestMeter::new(Some(Arc::new(f.service.store.clone())), &request, 1);
        meter.usage = Some(TokenUsage { input_tokens: 19, output_tokens: 8, ..Default::default() });
        // Dropping a cancelled/erroring stream runs the same finalization guard.
    }
    append_internal_event(
        &f.service.dispatcher,
        &sid,
        "run.finished",
        Some("cancelled-request"),
        json!({"status":"cancelled"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    f.service
        .store
        .read_with(|c| {
            assert_eq!(
                c.query_row("SELECT count(*),input_uncached,output_total FROM usage", [], |r| Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?
                )))?,
                (1, 19, 8)
            );
            Ok(())
        })
        .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_sql_errors_roll_back_event_and_are_logged() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.store.write_with(|tx,_|{tx.execute_batch("CREATE TEMP TRIGGER fail_meter BEFORE INSERT ON run BEGIN SELECT RAISE(ABORT,'meter injected failure'); END;")?;Ok(())}).unwrap();
    append_observed_event(
        &f.service.dispatcher,
        &sid,
        "run.started",
        Some("bad"),
        json!({"run_id":"bad"}),
        None,
        auth::now_ms(),
    );
    assert!(f.events(&sid, "run.started").is_empty());
    let errors = f.events(&sid, "error.recorded");
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["scope"], "run.started"); // Raw SQLite cause is logged before RPC redaction.
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_finished_summarizes_multistep_usage_tool_display_and_excludes_keepalive() {
    let f = Fixture::new();
    let sample_path = f._dir.path().join("sample.rs");
    std::fs::write(&sample_path, "fn alpha() {}\r\nfn beta() {}\r\n").unwrap();
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "ses-render-usage",
                json!({
                    "workspace_path": f._dir.path().to_string_lossy().to_string(),
                    "baseline_tier": "low",
                    "policy_id": "auto_approve"
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Keepalive event recorded before the turn must stay isolated from main turn usage and messages.
    let ka_payload = json!({
        "request_key": "ka-before",
        "provider": "test",
        "model": "one",
        "status": "succeeded",
        "duration_ms": 12,
        "usage": TokenUsage {
            input_tokens: 500,
            output_tokens: 1,
            cache_read_tokens: 9000,
            cache_write_tokens: 0,
            cache_write_known: true,
            ..Default::default()
        }
    });
    append_internal_event(&f.service.dispatcher, &sid, "cache.keepalive", None, ka_payload, None, auth::now_ms())
        .unwrap();

    // Step 1: tool call read + usage
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ToolCall {
            call_id: CallId::new("call_read_1"),
            name: "read".into(),
            input: json!({
                "path": "sample.rs",
                "rationale": "Read sample.rs lines to verify display formatting"
            }),
        },
        ModelEvent::Usage {
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 300,
                cache_read_tokens: 5000,
                cache_write_tokens: 1000,
                cache_write_known: true,
                ..Default::default()
            },
        },
    ]);
    // Step 2: final answer + usage
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "Read done.".into() },
        ModelEvent::Usage {
            usage: TokenUsage {
                input_tokens: 100,
                output_tokens: 500,
                cache_read_tokens: 5700,
                cache_write_tokens: 200,
                cache_write_known: true,
                ..Default::default()
            },
        },
    ]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-usage-1",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{"type": "text", "text": "read sample.rs"}]
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let tool_ev = f
        .events(&sid, "tool.state")
        .into_iter()
        .find(|e| e["state"] == "completed" && e["name"] == "read")
        .expect("completed read tool.state");
    let meta = &tool_ev["meta"];
    assert_eq!(meta["path"], "sample.rs");
    assert_eq!(meta["start_line"], 1);
    assert_eq!(meta["end_line"], 2);
    assert!(meta["returned_bytes"].as_u64().unwrap() > 0);
    assert!(meta["source_bytes"].as_u64().unwrap() > 0);
    assert_eq!(meta["rev_short"].as_str().unwrap().len(), 8);
    assert_eq!(meta["blake3"].as_str().unwrap().len(), 64);
    let display = &tool_ev["display"];
    assert_eq!(display["summary"], "sample.rs · 第 1–2 行");
    assert_eq!(display["kind"], "rust");
    let body = display["body"].as_str().unwrap();
    assert!(body.contains("1: fn alpha() {}"));
    assert!(body.contains("2: fn beta() {}"));
    assert!(!body.contains("blake3"));
    assert!(!body.contains("\r\n"));

    let fin = f.events(&sid, "run.finished").pop().expect("run.finished");
    let usage = &fin["usage"];
    // Step1 (100+5000+1000=6100) + Step2 (100+5700+200=6000) = 12100 total input
    assert_eq!(usage["uncached_input_tokens"], 200);
    assert_eq!(usage["cache_read_tokens"], 10700);
    assert_eq!(usage["cache_write_tokens"], 1200);
    assert_eq!(usage["input_tokens"], 12100);
    assert_eq!(usage["output_tokens"], 800);
    let rate = usage["cache_hit_rate"].as_f64().unwrap();
    assert!((rate - (10700.0_f64 / 12100.0_f64)).abs() < 0.001, "rate={rate}");

    // Evidence for ledger_append is sent separately so the read result remains valid JSON.
    let receipt = f.model.requests.lock().unwrap()[1].messages.last().unwrap().clone();
    assert_eq!(receipt.source, Provenance::CoreSynthetic);
    // Keepalive row stays intact in usage table with purpose='cache_keepalive' and creates 0 messages.
    f.service
        .store
        .read_with(|c| {
            let ka_count: i64 = c.query_row(
                "SELECT count(*) FROM usage WHERE purpose='cache_keepalive' AND cache_read=9000",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(ka_count, 1);
            let seq: i64 = c.query_row(
                "SELECT seq FROM event WHERE stream_id=?1 AND type='context.bridge_action' AND json_extract(payload_json,'$.name')='read'",
                [&sid], |r| r.get(0),
            )?;
            assert!(matches!(receipt.blocks.as_slice(), [Block::HarnessNote { source, text }]
                if source == "history" && text == &format!("read [#{seq}]")));
            let counts: (i64, i64) = c.query_row(
                "SELECT count(*), sum(id=?2) FROM message WHERE session_id=?1",
                (&sid, receipt.id.as_str()), |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(counts, (5, 1)); // Four turn messages and exactly one verified history receipt.
            let ka_msg_count: i64 = c.query_row(
                "SELECT count(*) FROM message WHERE session_id=?1 AND skeletal_summary LIKE '%ka-before%'",
                [&sid],
                |r| r.get(0),
            )?;
            assert_eq!(ka_msg_count, 0);
            Ok(())
        })
        .unwrap();
}

#[harness_fixture_test::test]
async fn tool_state_meta_records_edit_success_and_stale_failure() {
    let f = Fixture::new();
    std::fs::write(f._dir.path().join("target.txt"), "fn old_fn() {}\n").unwrap();
    let (_, rev_short) = harness_tools::files::compute_blake3(b"fn old_fn() {}\n");
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-edit-meta",
                json!({
                    "workspace_path": f._dir.path().to_string_lossy().to_string(),
                    "baseline_tier": "low",
                    "policy_id": "auto_approve"
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Step 1: stale edit (fails with STALE_REVISION), then valid edit (succeeds)
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::ToolCall {
            call_id: CallId::new("call_edit_stale"),
            name: "edit".into(),
            input: json!({
                "path": "target.txt",
                "expected_rev": "deadbeef",
                "edits": [{
                    "start": 1,
                    "end": 1,
                    "old_anchor": "fn old_fn() {}",
                    "new_text": "fn new_fn() {}"
                }],
                "rationale": "Test stale revision meta logging"
            }),
        },
        ModelEvent::ToolCall {
            call_id: CallId::new("call_edit_ok"),
            name: "edit".into(),
            input: json!({
                "path": "target.txt",
                "expected_rev": rev_short,
                "edits": [{
                    "start": 1,
                    "end": 1,
                    "old_anchor": "fn old_fn() {}",
                    "new_text": "fn new_fn() {}"
                }],
                "rationale": "Test successful edit meta logging"
            }),
        },
    ]);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "done".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-edit-meta-1",
                json!({
                    "session_id": sid,
                    "skip_prefetch": true,
                    "content": [{"type": "text", "text": "edit target.txt"}]
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let events = f.events(&sid, "tool.state");
    let stale_ev = events
        .iter()
        .find(|e| e["call_id"] == "call_edit_stale" && e["state"] == "failed")
        .expect("failed edit tool.state");
    assert_eq!(stale_ev["meta"]["path"], "target.txt");
    assert_eq!(stale_ev["meta"]["ok"], false);
    assert_eq!(stale_ev["meta"]["error_code"], "STALE_REVISION");
    assert_eq!(stale_ev["meta"]["new_text_chars"], 14);
    assert_eq!(stale_ev["meta"]["actual_rev_short"], rev_short);

    let ok_ev = events
        .iter()
        .find(|e| e["call_id"] == "call_edit_ok" && e["state"] == "completed")
        .expect("completed edit tool.state");
    assert_eq!(ok_ev["meta"]["path"], "target.txt");
    assert_eq!(ok_ev["meta"]["ok"], true);
    assert!(ok_ev["meta"]["error_code"].is_null());
    assert_eq!(ok_ev["meta"]["new_text_chars"], 14);
    assert_eq!(ok_ev["meta"]["before_rev_short"], rev_short);
    assert_eq!(ok_ev["meta"]["rev_short"].as_str().unwrap().len(), 8);
    assert_eq!(ok_ev["meta"]["blake3"].as_str().unwrap().len(), 64);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_fallback_meters_actual_route_without_relabelling_the_request() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.registry.register(ProviderEntry {
        id: "backup".into(),
        kind: "responses".into(),
        base_url: "https://relay.example/v1".into(),
        models: vec!["two".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    f.service.registry.set_test_availability("test", false);
    f.service.registry.set_test_availability("backup", true);
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute(
                "UPDATE tier_binding SET fallback_provider_id='backup',fallback_model_id='two',fallback_thinking='low'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::PartialUsage {
            usage: TokenUsage { input_tokens: 30, quota_bucket_id: Some("test:default".into()), ..Default::default() },
        },
        ModelEvent::Usage {
            usage: TokenUsage {
                input_tokens: 20,
                quota_bucket_id: Some("backup:reported".into()),
                ..Default::default()
            },
        },
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "meter-configured-backup",
                json!({
                    "session_id": sid, "skip_prefetch": true, "content": [{"type":"text","text":"fixture"}]
                }),
            ),
        )
        .await
        .unwrap();
    let samples = async |n: usize| {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let rows = f.events(&sid, "usage.recorded");
                if rows.len() >= n {
                    return rows;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    };
    let first = samples(1).await;
    let first = &first[0];
    assert_eq!(first["requested_route"], json!({"provider_id":"test","model_id":"one"}));
    assert_eq!(first["provider_id"], "backup");
    assert_eq!(first["effective_route"]["model_id"], "two");
    assert_eq!(first["effective_route"]["billing_profile"], "unknown");
    assert_eq!(first["quota_bucket_id"], "backup:default");
    assert_eq!(first["normalized"]["partial"], true);
    gate.notify_one();
    let final_rows = samples(2).await;
    assert_eq!(final_rows[1]["usage_id"], first["usage_id"]);
    assert_eq!(final_rows[1]["normalized"]["in"], 20);
    assert_eq!(final_rows[1]["quota_bucket_id"], "backup:reported");
    assert_eq!(final_rows[1]["normalized"]["partial"], false);
    gate.notify_one();
    f.finalized(&sid).await;
    let restored = f.restart();
    let values = restored
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT count(*) OVER (),u.provider_id,u.model_id,u.input_uncached,
            json_extract(u.native_json,'$.requested_route.provider_id'),
            json_extract(u.native_json,'$.effective_route.route')
         FROM usage u JOIN run r ON r.id=u.run_id WHERE r.session_id=?1",
                [&sid],
                |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, u64>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )?)
        })
        .unwrap();
    assert_eq!(values, (1, "backup".into(), "two".into(), 20, "test".into(), "api".into()));
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].provider_id.as_str(), "backup");
    assert_eq!(
        requests[0].quota_bucket_id.as_str(),
        "test:default",
        "do not change the adapter request for bookkeeping"
    );
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn reattaching_meter_keeps_effective_account_route_and_service_tier_local() {
    use harness_store::metering::RequestMeter;
    let f = Fixture::new();
    let sid = f.create();
    let request = PreparedRequest {
        session_id: sid.clone().into(),
        run_id: "meter-fenced".into(),
        step_id: "meter-step".into(),
        provider_id: "fixture".into(),
        model_id: "asked".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: "fixture:default".into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 100,
    };
    let opaque = "1".repeat(64);
    let mut previous = RequestMeter::new(Some(Arc::new(f.service.store.clone())), &request, 0);
    previous.observe_effective_route(&json!({
        "provider_id":"chatgpt","model_id":"wire","kind":"chatgpt","route":"chatgpt_oauth",
        "billing_profile":"chatgpt_subscription","quota_bucket_id":"chatgpt:subscription",
    }));
    previous.observe_effective_account(Some("alice@example.test"));
    previous.checkpoint();
    f.service
        .store
        .read_with(|c| {
            let valid: bool = c.query_row(
                "SELECT json_extract(native_json,'$.effective_account_ref') IS NULL FROM usage",
                [],
                |r| r.get(0),
            )?;
            assert!(valid);
            Ok(())
        })
        .unwrap();
    previous.observe_effective_account(Some(&opaque));
    previous.service_tier = Some("default".into());
    previous.requested_service_tier = Some("priority".into());
    previous.usage = Some(TokenUsage { input_tokens: 30, ..Default::default() });
    previous.usage_is_partial = true;
    previous.pause_at_fence().unwrap();
    drop(previous);
    let restored = f.restart();
    let mut attached = RequestMeter::attach_existing(Some(Arc::new(restored.store.clone())), request, None, true, None);
    assert_eq!(attached.effective_provider(), "chatgpt");
    attached.usage = Some(TokenUsage { input_tokens: 20, ..Default::default() });
    attached.usage_is_partial = false;
    attached.checkpoint(); // Drop updates the row but does not publish a usage event.
    drop(attached);
    restored
        .store
        .read_with(|c| {
            let (count, input, raw): (u64, u64, String) =
                c.query_row("SELECT count(*) OVER (), input_uncached,native_json FROM usage", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            assert_eq!((count, input), (1, 20));
            let raw: Value = serde_json::from_str(&raw)?;
            assert_eq!(raw["effective_account_ref"], opaque);
            assert_eq!(raw["effective_route"]["billing_profile"], "chatgpt_subscription");
            assert_eq!(raw["service_tier"], "default");
            assert_eq!(raw["requested_service_tier"], "priority");
            Ok(())
        })
        .unwrap();
    restored
        .store
        .read_with(|c| {
            let raw: String = c.query_row(
                "SELECT payload_json FROM event WHERE stream_id=?1 AND type='usage.recorded'",
                [&sid],
                |r| r.get(0),
            )?;
            assert!(!raw.contains(&opaque));
            assert!(!raw.contains("effective_account_ref"));
            Ok(())
        })
        .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_cache_write_lifetimes_survive_projection_and_reopen() {
    let f = Fixture::new();
    let sid = f.create();
    let usage = TokenUsage {
        input_tokens: 1000,
        cache_read_tokens: 4000,
        cache_write_tokens: 7000,
        cache_write_known: true,
        cache_write_30m_tokens: Some(3000),
        cache_write_12h_tokens: Some(4000),
        output_tokens: 20,
        ..Default::default()
    };
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::PartialUsage { usage: usage.clone() },
        ModelEvent::Usage { usage },
        ModelEvent::TextDelta { text: "fixture response".into() },
    ]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "ttl-ledger",
                json!({
                    "session_id":sid, "skip_prefetch": true, "content":[{"type":"text","text":"fixture"}]
                }),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let events = f.events(&sid, "usage.recorded");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["usage_id"], events[1]["usage_id"]);
    assert_eq!(events[0]["normalized"]["partial"], true);
    assert_eq!(events[1]["normalized"]["partial"], false);
    assert_eq!(events[1]["normalized"]["cache_write_30m"], 3000);
    assert_eq!(events[1]["normalized"]["cache_write_12h"], 4000);
    assert!(events[1]["normalized"]["cache_write_5m"].is_null());
    assert!(events[1]["normalized"]["cache_write_1h"].is_null());
    let restored = f.restart();
    restored.store.read_with(|c| {
        let reads = c.query_row(
            "SELECT input_uncached,cache_read,cache_write_total,cache_write_30m,cache_write_12h,cache_write_5m,cache_write_1h FROM usage",
            [], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?, row.get::<_, u64>(2)?,
                row.get::<_, u64>(3)?, row.get::<_, u64>(4)?,
                row.get::<_, Option<u64>>(5)?, row.get::<_, Option<u64>>(6)?)),
        )?;
        assert_eq!(reads,(1000,4000,7000,3000,4000,None,None));
        Ok(())
    }).unwrap();
}
