use harness_server::{
    auth::{self, Allowlist},
    replay::{LiveBlock, Subscribe, SubscribeOptions},
    Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::{DeviceScope, EventId, SessionId, Tier, WorkspaceId};
use serde_json::json;

#[test]
fn seven_streams_on_large_histories_read_only_their_new_events() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = StoreConfig::new(dir.path().join("data"));
    cfg.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
    let store = Store::open(cfg).unwrap();
    let token = auth::load_or_create_key(&dir.path().join("auth")).unwrap();
    let server = Server::new(
        store.clone(),
        Allowlist::new(vec!["127.0.0.1:8787".into()], vec!["http://127.0.0.1:8787".into()]).unwrap(),
    )
    .unwrap();
    server.auth.bootstrap(&token, 1000).unwrap();
    let admin = server.auth.by_token(&token, 1000).unwrap();

    // Seed workspace and 7 sessions, each with 3,000 events (21,000 total).
    let ws = WorkspaceId::new("ws-perf");
    let ws_id = ws.as_str().to_owned();
    store
        .write_with(move |tx, _| {
            tx.execute(
                "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES (?1,'/tmp/ws','/tmp/ws',1000)",
                [&ws_id],
            )?;
            Ok(())
        })
        .unwrap();

    let mut sessions = Vec::new();
    for s in 0..7 {
        let sid = SessionId::new(format!("ses-perf-{s}"));
        store
            .create_session(harness_store::CreateSessionRequest {
                session_id: sid.clone(),
                workspace_id: ws.clone(),
                title: format!("Session {s}"),
                baseline_tier: Tier::Med,
                backend_id: "test-backend".into(),
                model_id: "test-model".into(),
                features_json: json!({}),
                policy_json: json!({}),
                settings_json: json!({}),
                created_at_ms: 1000 + s as i64,
                event_id: EventId::new(format!("ev-create-{s}")),
                command: None,
            })
            .unwrap();
        // Bulk seed 3,000 events per stream inside one tx for fast test setup.
        let sid_str = sid.as_str().to_owned();
        store
            .write_with(move |tx, _| {
                let mut stmt = tx.prepare(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                     VALUES (?1,?2,?3,?4,1,?5,?6,?7)",
                )?;
                let mut seq = 2i64;
                stmt.execute((
                    format!("ev-rs-{s}"),
                    &sid_str,
                    seq,
                    "run.started",
                    2000i64,
                    "run-0",
                    r#"{"tier":"med"}"#,
                ))?;
                for i in 0..2997 {
                    seq += 1;
                    stmt.execute((
                        format!("ev-seed-{s}-{i}"),
                        &sid_str,
                        seq,
                        "message.part",
                        2000 + i as i64,
                        "run-0",
                        r#"{"message_id":"m-old","kind":"text","text":"chunk"}"#,
                    ))?;
                }
                seq += 1;
                stmt.execute((
                    format!("ev-fin-{s}"),
                    &sid_str,
                    seq,
                    "message.finalized",
                    6000i64,
                    "run-0",
                    r#"{"message_id":"m-old","role":"assistant","text":"done"}"#,
                ))?;
                seq += 1;
                stmt.execute((
                    format!("ev-rf-{s}"),
                    &sid_str,
                    seq,
                    "run.finished",
                    6001i64,
                    "run-0",
                    r#"{"run_id":"run-0","status":"succeeded","reason":"completed","pending_input_ids":[]}"#,
                ))?;
                tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", (seq, &sid_str))?;
                Ok(())
            })
            .unwrap();
        sessions.push(sid);
    }

    // Verify SQLite query plan uses event_finalized_msg index (no full-stream scan).
    let plan: String = store
        .read_with(|c| {
            let mut q = c.prepare(
                "EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND type='message.finalized' AND json_extract(payload_json,'$.message_id')=?2)",
            )?;
            let mut rows = q.query(["ses-perf-0", "m-live-0"])?;
            let mut details = Vec::new();
            while let Some(r) = rows.next()? {
                details.push(r.get::<_, String>(3)?);
            }
            Ok(details.join(" | "))
        })
        .unwrap();
    assert!(plan.contains("event_finalized_msg"), "expected query plan to use event_finalized_msg index, got: {plan}");

    // Subscribe tail on all 7 sessions.
    let mut sub = server
        .dispatcher
        .begin(
            &admin,
            Subscribe {
                session_ids: sessions.iter().map(|s| s.as_str().to_owned()).collect(),
                include_global: true,
                mode: "baseline".into(),
                cursor: None,
            },
            SubscribeOptions { live_deltas: true, ..Default::default() },
        )
        .unwrap()
        .subscription;
    loop {
        let msgs = server.dispatcher.poll(&mut sub).unwrap();
        if msgs.is_empty() || !sub.replay_pending() {
            break;
        }
    }

    // Simulate 10 streaming ticks across all 7 sessions (70 message.part commits + 70 set_live + 10 polls).
    let caught_up = sub.metrics.rows_read;
    for step in 1..=10 {
        for (idx, sid) in sessions.iter().enumerate() {
            let msg_id = format!("m-live-{idx}");
            let msg_id_for_ev = msg_id.clone();
            let sid_str = sid.as_str().to_owned();
            server
                .dispatcher
                .commit(|s| {
                    s.write_with(move |tx, _| {
                        let seq: i64 =
                            tx.query_row("SELECT last_seq + 1 FROM stream WHERE id=?1", [&sid_str], |r| r.get(0))?;
                        tx.execute("UPDATE stream SET last_seq=?1 WHERE id=?2", (seq, &sid_str))?;
                        tx.execute(
                            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                             VALUES (?1,?2,?3,'message.part',1,?4,'run-live',?5)",
                            (
                                format!("ev-live-{idx}-{step}"),
                                &sid_str,
                                seq,
                                10_000 + step as i64,
                                json!({"message_id": msg_id_for_ev, "kind": "text", "text": "delta"}).to_string(),
                            ),
                        )?;
                        Ok(())
                    })?;
                    Ok(())
                })
                .unwrap();
            server
                .dispatcher
                .set_live(LiveBlock {
                    session_id: sid.as_str().to_owned(),
                    message_id: msg_id,
                    rev: step.to_string(),
                    text: "delta".repeat(step),
                    reasoning: String::new(),
                    thinking_tokens: None,
                    updated_at_ms: None,
                })
                .unwrap();
        }
        let msgs = server.dispatcher.poll(&mut sub).unwrap();
        assert!(!msgs.is_empty());
    }
    let (streamed, asked_for) = (sub.metrics.rows_read, sub.metrics.rows_requested);
    assert_eq!(streamed - caught_up, 70, "a poll reads the new events, not the history before them");

    // The WebSocket polls on every tick, also when nothing happens.
    for _ in 0..30 {
        let msgs = server.dispatcher.poll(&mut sub).unwrap();
        assert!(msgs.is_empty());
    }
    assert_eq!(sub.metrics.rows_requested, asked_for, "an idle poll sends no query for events");

    let ctx = harness_runtime::reconstruct_session_context_from_events(&store, &sessions[0]).unwrap();
    assert_eq!(ctx.completed_turns, 1);
    assert!(admin.scopes.contains(&DeviceScope::Read));
}
