use super::w11_review_tests::{command, Fixture};
use super::*;
use harness_types::{NativeItem, TokenUsage};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_every_round_has_usage_and_terminal_run() {
    let f = Fixture::new();
    let sid = f.create();
    for i in 0..3 {
        let mut events = vec![ModelEvent::TextDelta {
            text: "metered".into(),
        }];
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
        f.service.turn_send(&f.admin,command(&format!("meter-{i}"),json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]}))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_subagent_prefetch_are_separate_and_mirrors_not_billed() {
    let f = Fixture::new();
    let sid = f.create();
    for (call, trigger, kind) in [
        ("child", "anti_slump", "subagent.completed"),
        ("prefetch", "prefetch", "subagent.failed"),
    ] {
        let p = json!({"call_id":"reused-tool-call-id","usage_request_key":call,"trigger":trigger,"tier":"low","provider":"claude-bridge","model":"haiku","duration_ms":5,"usage":TokenUsage{input_tokens:2,output_tokens:4,cache_write_tokens:12,cache_write_known:true,..Default::default()}});
        // Duplicate delivery and tool/outcome mirrors must not create extra cost rows.
        for _ in 0..2 {
            append_internal_event(
                &f.service.dispatcher,
                &sid,
                kind,
                None,
                p.clone(),
                None,
                auth::now_ms(),
            )
            .unwrap();
        }
        append_internal_event(
            &f.service.dispatcher,
            &sid,
            "tool.state",
            None,
            p.clone(),
            None,
            auth::now_ms(),
        )
        .unwrap();
        append_internal_event(
            &f.service.dispatcher,
            &sid,
            "prefetch.outcome",
            None,
            p,
            None,
            auth::now_ms(),
        )
        .unwrap();
    }
    f.service.store.read_with(|c| {
        let mut q=c.prepare("SELECT purpose,count(*),sum(input_uncached),sum(cache_write_total),cache_write_5m,cache_write_1h FROM usage GROUP BY purpose ORDER BY purpose")?;
        let rows=q.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,Option<i64>>(4)?,r.get::<_,Option<i64>>(5)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
        assert_eq!(rows,vec![("prefetch".into(),1,2,12,None,None),("subagent".into(),1,2,12,None,None)]);
        assert_eq!(c.query_row("SELECT count(*) FROM run WHERE ended_at_ms IS NOT NULL",[],|r|r.get::<_,i64>(0))?,2);
        Ok(())
    }).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
        let mut meter = harness_store::metering::RequestMeter::new(
            Some(Arc::new(f.service.store.clone())),
            &request,
            1,
        );
        meter.usage = Some(TokenUsage {
            input_tokens: 19,
            output_tokens: 8,
            ..Default::default()
        });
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
                c.query_row(
                    "SELECT count(*),input_uncached,output_total FROM usage",
                    [],
                    |r| Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?
                    ))
                )?,
                (1, 19, 8)
            );
            Ok(())
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metering_sql_errors_roll_back_event_and_are_logged() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.store.write_with(|tx,_|{tx.execute_batch("CREATE TRIGGER fail_meter BEFORE INSERT ON run BEGIN SELECT RAISE(ABORT,'meter injected failure'); END;")?;Ok(())}).unwrap();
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
