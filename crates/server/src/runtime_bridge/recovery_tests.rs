use super::w11_review_tests::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_skips_malformed_pending_input_and_resumes_the_next() {
    let f = Fixture::new();
    let sid = f.create();
    let contents = serde_json::to_vec(&[Block::Text { text: "queued".into() }]).unwrap();
    let content_ref = f.service.store.put_blob(&contents, "application/json").unwrap();
    for id in [json!(null), json!(42), json!("good")] {
        append_internal_event(
            &f.service.dispatcher,
            &sid,
            "input.enqueued",
            None,
            json!({
                "admission_version":1, "input_id":id, "message_id":"msg-good", "content_ref":content_ref,
                "requested_delivery":"queue", "skip_prefetch":true, "device_id":f.admin.id,
            }),
            None,
            auth::now_ms(),
        )
        .unwrap();
    }
    f.service.shutdown().await;
    let restarted = f.restart();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let starts = f.events(&sid, "run.started");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["input_ids"], json!(["good"]));
    restarted.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_reserves_undispatched_input_once_and_does_not_resend_a_claim() {
    let f = Fixture::new();
    let sid = f.create();
    let contents = serde_json::to_vec(&[Block::Text { text: "durable queued input".into() }]).unwrap();
    let content_ref = f.service.store.put_blob(&contents, "application/json").unwrap();
    for input_id in ["maybe-sent", "never-sent"] {
        append_internal_event(
            &f.service.dispatcher,
            &sid,
            "input.enqueued",
            None,
            json!({
                "input_id": input_id, "message_id":format!("msg-{input_id}"), "requested_delivery":"queue",
                "content_ref":content_ref, "admission_version":1, "skip_prefetch":true, "device_id":f.admin.id,
            }),
            None,
            auth::now_ms(),
        )
        .unwrap();
    }
    append_internal_event(
        &f.service.dispatcher,
        &sid,
        "run.started",
        Some("dead"),
        json!({"run_id":"dead"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    append_internal_event(&f.service.dispatcher, &sid, "input.dispatching", Some("dead"), json!({"input_id":"maybe-sent","run_id":"dead","step_id":"dead-step-2","message_id":"msg-maybe-sent","segment_ref":content_ref}), None, auth::now_ms()).unwrap();
    f.service.shutdown().await;
    let restarted = f.restart();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if f.events(&sid, "run.finished").len() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the never-dispatched input should resume");
    let uncertain = f.events(&sid, "input.uncertain");
    assert_eq!(uncertain.len(), 1);
    assert_eq!(uncertain[0]["input_id"], "maybe-sent");
    let starts = f.events(&sid, "run.started");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1]["input_ids"], json!(["never-sent"]));
    restarted.shutdown().await;
    let again = f.restart();
    assert_eq!(f.events(&sid, "run.started").len(), 2);
    assert_eq!(f.events(&sid, "input.uncertain").len(), 1);
    again.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn cold_start_compensates_an_uncommitted_file_rewind() {
    use harness_runtime::rewind::{execute_store_revert_with_hook, RestoreApplyHook, RevertRequest};
    use harness_store::StoreError;
    use harness_types::rpc::RevertMode;

    struct LostProcess;
    impl RestoreApplyHook for LostProcess {
        fn before_apply(&self, _: &Path) -> std::io::Result<()> {
            Ok(())
        }
        fn before_store_commit(&self) -> std::result::Result<(), StoreError> {
            Err(StoreError::ChannelClosed)
        }
        fn before_compensate(&self, _: &Path) -> std::io::Result<()> {
            Err(std::io::Error::other("process disappeared before compensation"))
        }
    }

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::vanilla_classic());
    gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(&sid));
    gateway.write("lost.txt", "after", harness_tools::WriteOptions::default()).unwrap();
    let seq = f.seq(&sid);
    let err = execute_store_revert_with_hook(
        &f.service.store,
        &RevertRequest {
            session_id: SessionId::new(&sid),
            target: RevertTarget::Seq(1),
            mode: RevertMode::FilesOnly,
            workspace_root: Some(root.clone()),
            context_revert_mode: ContextRevertMode::Truncate,
            expected_seq: Some(seq.parse().unwrap()),
            operation_id: None,
        },
        &ContextAssemblyConfig::default(),
        &HarnessFeatures::default(),
        Some(Arc::new(LostProcess)),
    )
    .unwrap_err();
    assert!(err.to_string().contains("process disappeared before compensation"));
    assert!(!root.join("lost.txt").exists());
    // Scoped in-process recovery must not touch intents belonging to live rewind attempts.
    f.service.recover_interrupted(Some(&sid), "用户停止").unwrap();
    assert!(!root.join("lost.txt").exists());
    f.service.shutdown().await;
    for _ in 0..2 {
        let restarted = f.restart();
        assert_eq!(std::fs::read(root.join("lost.txt")).unwrap(), b"after");
        assert_eq!(f.seq(&sid), seq);
        restarted.shutdown().await;
    }
}

fn abandon(f: &Fixture, sid: &str, run: &str) -> String {
    append_internal_event(
        &f.service.dispatcher,
        sid,
        "run.started",
        Some(run),
        json!({"run_id":run}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    let (permission, _, _) = f.service.permissions.request_permission(sid, "orphan", "bash", json!([])).unwrap();
    permission
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_retires_runs_and_permissions_once_and_preserves_completed_runs() {
    let f = Fixture::new();
    let sid = f.create();
    append_internal_event(
        &f.service.dispatcher,
        &sid,
        "run.started",
        Some("done"),
        json!({"run_id":"done"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    append_internal_event(
        &f.service.dispatcher,
        &sid,
        "run.finished",
        Some("done"),
        json!({"status":"succeeded"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    // The durable run table enforces one active parent run per session.
    let permission = abandon(&f, &sid, "old-run");
    let restored = f.restart();
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[1]["status"], "cancelled");
    assert_eq!(finished[1]["reason"], "宿主重启中断，可重试");
    f.service
        .store
        .read_with(|c| {
            assert_eq!(
                c.query_row("SELECT state FROM run WHERE id='old-run'", [], |r| r.get::<_, String>(0))?,
                "cancelled"
            );
            assert_eq!(
                c.query_row(
                    "SELECT count(*) FROM usage WHERE run_id IN ('old-run','done') AND source='unknown'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                2
            );
            Ok(())
        })
        .unwrap();
    let resolved = f.events(&sid, "permission.resolved");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["permission_id"], permission);
    let seq = f.seq(&sid);
    let _again = f.restart();
    assert_eq!(seq, f.seq(&sid));
    assert!(restored.permissions.entries.lock().unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_without_actor_repairs_residual_state_even_when_backend_cannot_be_loaded() {
    let f = Fixture::new();
    let sid = f.create();
    let permission = abandon(&f, &sid, "old-run");
    let previous = f.service.sessions.lock().unwrap().remove(&sid).unwrap();
    previous.handle.shutdown().await.unwrap();
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute("DELETE FROM tier_binding", [])?;
            Ok(())
        })
        .unwrap();
    for id in ["stop-once", "stop-again"] {
        let reply = f
            .service
            .turn_interrupt(&f.admin, command(id, json!({"session_id":sid,"run_id":"old-run"})))
            .await
            .unwrap();
        assert_eq!(reply["status"], "already_terminal");
    }
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    assert_eq!(f.events(&sid, "run.finished")[0]["reason"], "用户停止");
    assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
    assert_eq!(f.events(&sid, "permission.resolved")[0]["reason"], "用户停止");
    assert!(f.service.sessions.lock().unwrap().is_empty());
    let late = f
        .service
        .permission_reply(&f.admin, command("late", json!({"permission_id":permission,"decision":"once"})))
        .unwrap();
    assert_eq!(late["status"], "already_resolved");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarted_claude_bridge_approval_continues_and_stop_retires_blocked_approval() {
    let mut f = Fixture::new();
    let sid = f.create();
    abandon(&f, &sid, "before-restart");
    f.service = f.restart();
    let script = f._dir.path().join("approval-bridge.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';
const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',async line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',warnings:[]}}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
 if(r.op!=='send_turn')return;
 const env=Object.values(p.mcp_servers)[0].env;
 const response=await fetch(env.HARNESS_MCP_ENDPOINT,{method:'POST',headers:{'Content-Type':'application/json','X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN},body:JSON.stringify({tool:'write',arguments:{path:p.prompt.includes('STOP_BLOCKED')?'stopped.txt':'approved.txt',content:'approved content',rationale:'Create the explicitly requested local test artifact.'}})});
 const result=await response.json();
 emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'fake-'+process.pid,uuid:'approved-anchor',message:{content:[{type:'text',text:result.ok?'APPROVAL_OK':result.output}]}}});
 emit({type:'event',event:'turn_completed',data:{session_id:'fake-'+process.pid,safe_rewind_anchor:'approved-anchor',is_error:!result.ok}});
 emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
        rpc_timeout: Duration::from_secs(3),
        shutdown_timeout: Duration::from_millis(50),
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
    for (index, prompt) in [(1, "APPROVE"), (2, "STOP_BLOCKED")] {
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("new-{index}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":prompt}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "permission.requested").len() < index + 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let permission = f.events(&sid, "permission.requested").last().unwrap()["permission_id"].clone();
        if index == 1 {
            f.service
                .permission_reply(&f.admin, command("allow-new", json!({"permission_id":permission,"decision":"once"})))
                .unwrap();
        } else {
            let run = f.events(&sid, "run.started").last().unwrap()["run_id"].clone();
            f.service
                .turn_interrupt(&f.admin, command("stop-blocked", json!({"session_id":sid,"run_id":run})))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < index + 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            f.events(&sid, "run.finished").last().unwrap()["status"],
            if index == 1 { "succeeded" } else { "cancelled" }
        );
        assert!(f.events(&sid, "permission.resolved").iter().any(|p| p["permission_id"] == permission));
    }
    assert!(f.events(&sid, "message.finalized").iter().any(|m| m["text"] == "APPROVAL_OK"));
    bridge.shutdown(Duration::from_millis(100)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn part_compaction_preserves_history_resume_and_startup_watermark() {
    use crate::replay::{Cursor, Subscribe};
    use harness_store::part_compaction as parts;
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let dispatcher = &f.service.dispatcher;
    let append = |run: &str, kind: &str, data: Value| {
        append_internal_event(dispatcher, &sid, kind, Some(run), data, None, auth::now_ms()).unwrap()
    };
    let chunk =
        |run: &str, text: &str| append(run, "message.part", json!({"message_id":run,"kind":"text","text":text}));
    let rows = |run: &str| {
        store
            .read_with(|c| {
                Ok(c.query_row("SELECT count(*) FROM event WHERE run_id=?1 AND type='message.part'", [run], |r| {
                    r.get::<_, usize>(0)
                })?)
            })
            .unwrap()
    };
    // Create a genuinely old start, then mark the same watermark migration 13 would record.
    append("old", "run.started", json!({"run_id":"old"}));
    store.write_with(|tx,_| {tx.execute("UPDATE meta SET value_json=(SELECT CAST(seq AS TEXT) FROM sqlite_sequence WHERE name='event') WHERE key='part_compaction_start'",[])?;Ok(())}).unwrap();
    chunk("old", "旧");
    chunk("old", "🧭");
    append("old", "run.finished", json!({"status":"succeeded"}));
    append("error", "run.started", json!({"run_id":"error"}));
    let values = ["中", "文🙂", "é", "尾"];
    let seqs: Vec<_> = values.iter().map(|text| chunk("error", text)).collect();
    append("error", "message.finalized", json!({"role":"assistant","message_id":"error","text":values.concat()}));
    append("error", "run.finished", json!({"status":"failed"}));
    append("next", "run.started", json!({"run_id":"next"}));
    chunk("next", "仍");
    chunk("next", "在跑");
    let snapshot = store.list_events(&sid, 0, u32::MAX).unwrap();
    let request = |mode: &str, cursor| Subscribe {
        session_ids: vec![sid.clone()],
        include_global: false,
        mode: mode.into(),
        cursor,
    };
    let key = dispatcher.begin(&f.admin, request("baseline", None)).unwrap().subscription.key;
    let gseq = |seq| snapshot.iter().find(|e| e.seq == seq).unwrap().gseq;
    let mut expected = Vec::new();
    for after in seqs[0] - 1..=seqs[3] {
        for before in seqs[0]..=seqs[3] + 1 {
            for limit in [1, 2, 32] {
                expected.push((
                    after,
                    before,
                    limit,
                    dispatcher.history_page(&sid, after, Some(before), limit).unwrap(),
                ));
            }
        }
    }
    let resumed_text = |seq| {
        let cursor = Cursor {
            subscription_key: key.clone(),
            log_epoch: dispatcher.log_epoch.clone(),
            gseq: gseq(seq).to_string(),
        };
        let replay = dispatcher.begin(&f.admin, request("resume", Some(cursor))).unwrap();
        replay
            .notifications
            .iter()
            .filter_map(|frame| {
                let e = &frame["params"];
                assert!(e.get("part_boundaries").is_none());
                if e["type"] != "message.part" || e["run_id"] != "error" {
                    return None;
                }
                assert!(e["data"].get("coalesced_from_gseq").is_none());
                Some(e["data"]["text"].as_str().unwrap().to_owned())
            })
            .collect::<Vec<_>>()
    };
    let before: Vec<_> = seqs.iter().map(|&seq| resumed_text(seq)).collect();
    let complete = dispatcher.history_page(&sid, 0, None, 32).unwrap();
    persistence::compact_turn_parts(dispatcher, &sid, "error").unwrap();
    assert_eq!(rows("error"), 1);
    assert_eq!(dispatcher.history_page(&sid, 0, None, 32).unwrap(), complete);
    assert_eq!(rows("next"), 2);
    assert_eq!(store.list_events(&sid, 0, u32::MAX).unwrap(), snapshot);
    for (after, before, limit, page) in expected {
        assert_eq!(
            dispatcher.history_page(&sid, after, Some(before), limit).unwrap(),
            page,
            "{after}/{before}/{limit}"
        );
    }
    for (i, &seq) in seqs.iter().enumerate() {
        assert_eq!(resumed_text(seq), before[i]);
        let prefix = values[..=i].concat();
        assert_eq!(prefix + &before[i].concat(), values.concat());
    }
    let old: Vec<_> = snapshot.into_iter().filter(|e| e.run_id.as_ref().is_some_and(|r| r.as_str() == "old")).collect();
    let restored = f.restart();
    assert_eq!(rows("old"), 2);
    assert_eq!(rows("next"), 1);
    assert!(restored.store.read_with(parts::pending_runs).unwrap().is_empty());
    let after = store.list_events(&sid, 0, u32::MAX).unwrap();
    assert_eq!(
        after.iter().filter(|e| e.run_id.as_ref().is_some_and(|r| r.as_str() == "old")).cloned().collect::<Vec<_>>(),
        old
    );
    assert!(after.iter().any(|e| e.run_id.as_ref().is_some_and(|r| r.as_str() == "next")
        && e.event_type == "run.finished"
        && e.payload_json["status"] == "cancelled"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_terminal_is_visible_with_compaction_or_a_preserved_retry_marker() {
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let dispatcher = &f.service.dispatcher;
    let seed = |run: &str| {
        append_internal_event(dispatcher, &sid, "run.started", Some(run), json!({"run_id":run}), None, auth::now_ms())
            .unwrap();
        for text in ["中", "🙂"] {
            append_internal_event(
                dispatcher,
                &sid,
                "message.part",
                Some(run),
                json!({"message_id":run,"text":text}),
                None,
                auth::now_ms(),
            )
            .unwrap();
        }
    };
    let finish = |run: &str| {
        persistence::persist_terminal(
            dispatcher,
            &sid,
            run,
            &[PersistentEvent::RunFinished {
                run_id: RunId::new(run),
                status: RunStatus::Cancelled,
                reason: "test".into(),
                pending_input_ids: vec![],
                reverted_to_baseline_tier: None,
                usage: None,
                truncation: None,
            }],
        )
        .unwrap()
    };
    let state = |run: &str| {
        store.read_with(|c| Ok(c.query_row("SELECT sum(type='message.part'),sum(type='run.finished'),(SELECT count(*) FROM part_compaction_pending WHERE run_id=?1) FROM event WHERE run_id=?1",[run],|r|Ok((r.get::<_,usize>(0)?,r.get::<_,usize>(1)?,r.get::<_,usize>(2)?)))?)).unwrap()
    };
    seed("success");
    finish("success");
    assert_eq!(state("success"), (1, 1, 0));
    seed("retry");
    store.write_with(|tx,_|{tx.execute_batch("CREATE TEMP TRIGGER fail_compaction BEFORE DELETE ON event WHEN old.type='message.part' BEGIN SELECT RAISE(ABORT,'injected failure'); END;")?;Ok(())}).unwrap();
    finish("retry");
    assert_eq!(state("retry"), (2, 1, 1));
    store
        .write_with(|tx, _| {
            tx.execute_batch("DROP TRIGGER fail_compaction")?;
            Ok(())
        })
        .unwrap();
    let _restored = f.restart();
    assert_eq!(state("retry"), (1, 1, 0));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_terminal_survives_a_compaction_that_rolls_back_the_outer_transaction() {
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let dispatcher = &f.service.dispatcher;
    let run = "rollback";
    append_internal_event(dispatcher, &sid, "run.started", Some(run), json!({"run_id":run}), None, auth::now_ms())
        .unwrap();
    for text in ["中", "🙂"] {
        append_internal_event(
            dispatcher,
            &sid,
            "message.part",
            Some(run),
            json!({"message_id":run,"text":text}),
            None,
            auth::now_ms(),
        )
        .unwrap();
    }
    let before = store.list_events(&sid, 0, u32::MAX).unwrap();
    store.write_with(|tx, _| {
        tx.execute_batch("CREATE TEMP TRIGGER rollback_compaction BEFORE DELETE ON event WHEN old.type='message.part' BEGIN SELECT RAISE(ROLLBACK,'injected transaction rollback'); END;")?;
        Ok(())
    }).unwrap();
    persistence::persist_terminal(
        dispatcher,
        &sid,
        run,
        &[PersistentEvent::RunFinished {
            run_id: RunId::new(run),
            status: RunStatus::Cancelled,
            reason: "test rollback".into(),
            pending_input_ids: vec![],
            reverted_to_baseline_tier: None,
            usage: None,
            truncation: None,
        }],
    )
    .unwrap();
    let after = store.list_events(&sid, 0, u32::MAX).unwrap();
    assert_eq!(&after[..before.len()], &before);
    assert_eq!(after.len(), before.len() + 1);
    let terminal = after.last().unwrap();
    assert_eq!(terminal.event_type, "run.finished");
    assert_eq!(terminal.seq, before.last().unwrap().seq + 1);
    assert_eq!(terminal.payload_json["status"], "cancelled");
    assert_eq!(terminal.payload_json["reason"], "test rollback");
    assert_eq!(store.read_with(harness_store::part_compaction::pending_runs).unwrap(), vec![(sid.clone(), run.into())]);
    let physical = store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT count(*), count(part_boundaries) FROM event WHERE run_id=?1 AND type='message.part'",
                [run],
                |row| Ok((row.get::<_, usize>(0)?, row.get::<_, usize>(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(physical, (2, 0));
}

/// 长回合要分多次短写压缩，别的写入才不会等上几十秒 / A long turn is folded in several short writes, so other writes never wait for all of it.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_turn_is_folded_in_several_short_writes() {
    use harness_store::part_compaction as parts;
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let dispatcher = &f.service.dispatcher;
    let seed = |run: &'static str| {
        append_internal_event(dispatcher, &sid, "run.started", Some(run), json!({"run_id":run}), None, auth::now_ms())
            .unwrap();
        let sid = sid.clone();
        store.write_with(move |tx, _| {
            tx.execute("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
                INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,run_id,payload_json)
                SELECT ?2||'-'||i,?1,(SELECT last_seq FROM stream WHERE id=?1)+i,'message.part',1,i,?2,json_object('message_id',?2,'text','字') FROM n", (&sid, run))?;
            tx.execute("UPDATE stream SET last_seq=last_seq+3000 WHERE id=?1", [&sid])?;
            parts::mark_pending(tx, &sid, run)
        }).unwrap();
    };
    let rows = |run: &str| {
        store
            .read_with(|c| {
                Ok(c.query_row("SELECT count(*) FROM event WHERE run_id=?1 AND type='message.part'", [run], |r| {
                    r.get::<_, usize>(0)
                })?)
            })
            .unwrap()
    };
    for run in ["stopped", "committed"] {
        seed(run);
        if run == "committed" {
            append_internal_event(
                dispatcher,
                &sid,
                "run.finished",
                Some(run),
                json!({"run_id":run,"status":"succeeded"}),
                None,
                auth::now_ms(),
            )
            .unwrap();
        }
        let before = store.list_events(&sid, 0, u32::MAX).unwrap();
        let writes = store.write_generation();
        if run == "committed" {
            persistence::compact_turn_parts(dispatcher, &sid, run).unwrap();
        } else {
            persistence::append_finished_event(
                dispatcher,
                &sid,
                run,
                json!({"run_id":run,"status":"cancelled"}),
                auth::now_ms(),
            )
            .unwrap();
        }
        let writes = store.write_generation() - writes;
        assert!(writes >= 3, "{run}: 3000 parts were folded in {writes} write(s)");
        assert_eq!(rows(run), 3);
        let after = store.list_events(&sid, 0, u32::MAX).unwrap();
        assert_eq!(&after[..before.len()], &before);
    }
    assert!(store.read_with(parts::pending_runs).unwrap().is_empty());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_pages_widen_rows_filter_child_types_and_defer_tool_content() {
    use crate::replay::{HISTORY_PAGE_ROWS, PAGE_BYTES};
    let f = Fixture::new();
    let sid = f.create();
    let dispatcher = &f.service.dispatcher;
    let append = |kind: &str, data: Value| {
        append_internal_event(dispatcher, &sid, kind, Some("r"), data, None, auth::now_ms()).unwrap()
    };
    let read_all = |child: bool, limit: usize| {
        let (mut after, mut pages, mut out) = (0u64, 0, Vec::new());
        loop {
            let page = dispatcher.history_page_with_window(&sid, after, None, limit, false, false, child).unwrap();
            pages += 1;
            assert!(serde_json::to_vec(&page).unwrap().len() <= PAGE_BYTES);
            let events = page["events"].as_array().unwrap().clone();
            assert!(events.len() <= limit.min(HISTORY_PAGE_ROWS));
            out.extend(events);
            match page["next_cursor"].as_str() {
                Some(next) => {
                    let next: u64 = next.parse().unwrap();
                    assert!(next > after);
                    after = next;
                }
                None => return (out, pages),
            }
        }
    };
    append("run.started", json!({"run_id":"r"}));
    // 一段超过行数上限的连续排除行 / A run of excluded rows longer than the row cap.
    for i in 0..(HISTORY_PAGE_ROWS + 40) {
        append(if i % 2 == 0 { "job.changed" } else { "file.change" }, json!({"job_id":format!("j{i}"),"path":"a"}));
    }
    let big = "x".repeat(4 * 1024);
    for i in 0..120 {
        append(
            "tool.state",
            json!({"call_id":format!("c{i}"),"name":"read","state":"completed","h_summary":"sum","command_summary":"cmd","output":big,"display":{"kind":"text","text":"d"}}),
        );
    }
    append(
        "tool.state",
        json!({"call_id":"rep","name":"report","state":"completed","arguments":{"text":"done"},"output":"ok"}),
    );
    append("file.preflight", json!({"path":"a"}));
    append("preflight.checked", json!({"ok":true}));
    append("run.finished", json!({"status":"succeeded"}));

    // A: 行数上限放宽后，字节上限仍让页提前结束 / Byte cap still ends pages under the wider row cap.
    let first = dispatcher.history_page_with_window(&sid, 0, None, 500, false, false, false).unwrap();
    let n = first["events"].as_array().unwrap().len();
    assert!(n > 32, "row cap widened beyond the baseline page: {n}");
    let (full, full_pages) = read_all(false, 500);
    assert!(full_pages >= 3, "120 x 4KB outputs must span several 256KB pages");
    // session.created + run.started + 排除行 + 工具 + 预检 + run.finished
    assert_eq!(full.len(), 2 + HISTORY_PAGE_ROWS + 40 + 121 + 2 + 1);
    let mut seqs: Vec<u64> = full.iter().map(|e| e["seq"].as_str().unwrap().parse().unwrap()).collect();
    let sorted = {
        let mut s = seqs.clone();
        s.dedup();
        s
    };
    assert_eq!(seqs.len(), sorted.len());
    seqs.sort();

    // B + C: 子会话视图过滤类型、游标连续，工具输出不下发 / Child view filters types, keeps cursors, defers tool output.
    let (child, child_pages) = read_all(true, 500);
    assert!(child_pages < full_pages);
    let types: Vec<&str> = child.iter().map(|e| e["type"].as_str().unwrap()).collect();
    for t in crate::replay::CHILD_VIEW_EXCLUDED_TYPES {
        assert!(!types.contains(&t), "{t} leaked");
    }
    assert_eq!(child.len(), 2 + 121 + 1, "filtered run must not stop the cursor early");
    assert_eq!(types.last(), Some(&"run.finished"));
    for e in child.iter().filter(|e| e["type"] == "tool.state" && e["data"]["name"] == "read") {
        let d = &e["data"];
        assert!(d.get("output").is_none() && d.get("display").is_none() && d.get("error").is_none());
        assert_eq!(d["replay_content_deferred"], true);
        assert_eq!(d["h_summary"], "sum");
        assert_eq!(d["command_summary"], "cmd");
        assert_eq!(d["state"], "completed");
    }
    let report = child.iter().find(|e| e["data"]["call_id"] == "rep").unwrap();
    assert_eq!(report["data"]["arguments"]["text"], "done");
    // 点开时 tool.content 取回完整输出 / tool.content still returns the full fields on demand.
    let tool = child.iter().find(|e| e["data"]["call_id"] == "c3").unwrap();
    let mut offset = 0u64;
    let mut text = String::new();
    loop {
        let chunk = dispatcher.tool_content(json!({"session_id":sid,"seq":tool["seq"],"offset":offset})).unwrap();
        text.push_str(chunk["text"].as_str().unwrap());
        match chunk["next_offset"].as_u64() {
            Some(n) => offset = n,
            None => break,
        }
    }
    let fields: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(fields["output"], big);
    assert_eq!(fields["display"]["text"], "d");
    // 小 limit 下游标仍正确 / Cursors stay correct with tiny limits too.
    let (tiny, _) = read_all(true, 7);
    assert_eq!(
        tiny.iter().map(|e| e["seq"].clone()).collect::<Vec<_>>(),
        child.iter().map(|e| e["seq"].clone()).collect::<Vec<_>>()
    );
}

/// 单会话恢复在写线程里跑，不能扫整张事件表 / Single-session recovery runs on the writer thread and must not scan the event table.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_recovery_statements_use_the_stream_index() {
    let f = Fixture::new();
    use super::recovery::{SESSION_OPEN_INPUTS_SQL, SESSION_OPEN_PERMISSIONS_SQL, SESSION_OPEN_RUNS_SQL};
    let plans = f
        .service
        .store
        .read_with(|c| {
            let mut plans = Vec::new();
            for sql in [SESSION_OPEN_PERMISSIONS_SQL, SESSION_OPEN_RUNS_SQL, SESSION_OPEN_INPUTS_SQL] {
                let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let mut rows = q.query(["s"])?;
                let mut plan = Vec::<String>::new();
                while let Some(r) = rows.next()? {
                    plan.push(r.get(3)?);
                }
                plans.push(plan);
            }
            Ok(plans)
        })
        .unwrap();
    for plan in &plans {
        let event_steps: Vec<&String> = plan
            .iter()
            .filter(|step| step.contains(" e ") || step.contains(" r ") || step.ends_with(" e") || step.ends_with(" r"))
            .collect();
        assert!(event_steps.len() >= 2, "{plan:#?}");
        for step in event_steps {
            assert!(
                step.contains("USING INDEX event_stream_type_seq (stream_id=? AND type=?")
                    || step.contains("INDEX event_run_finished (stream_id=? AND run_id=?"),
                "must search by stream and type or run: {plan:#?}"
            );
        }
    }
}

/// 热切时限内跑的恢复读取不能扫事件表 / The restore read inside the hot-switch deadline must not scan events.
#[harness_fixture_test::test]
async fn pending_input_restore_seeks_the_stream_index() {
    use super::recovery::PENDING_INPUTS_SQL;
    let f = Fixture::new();
    let plan = f
        .service
        .store
        .read_with(|c| {
            let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {PENDING_INPUTS_SQL}"))?;
            let steps = q
                .query_map([None::<&str>], |row| row.get::<_, String>(3))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(steps)
        })
        .unwrap();
    let event_steps: Vec<_> = plan
        .iter()
        .filter(|s| ["SEARCH e ", "SCAN e", "SEARCH d ", "SCAN d"].iter().any(|p| s.starts_with(p)))
        .collect();
    assert_eq!(event_steps.len(), 2, "{plan:#?}");
    assert!(event_steps.iter().all(|s| s.contains("event_stream_type_seq (stream_id=? AND type=?")), "{plan:#?}");
}

#[harness_fixture_test::test]
async fn recovery_matches_terminal_ids_without_a_correlated_event_scan() {
    use super::recovery::{
        ALL_OPEN_INPUTS_SQL, ALL_OPEN_PERMISSIONS_SQL, SESSION_OPEN_INPUTS_SQL, SESSION_OPEN_PERMISSIONS_SQL,
    };
    let f = Fixture::new();
    f.service
        .store
        .read_with(|c| {
            for sql in
                [ALL_OPEN_INPUTS_SQL, ALL_OPEN_PERMISSIONS_SQL, SESSION_OPEN_INPUTS_SQL, SESSION_OPEN_PERMISSIONS_SQL]
            {
                let all_streams = sql.contains("LEFT JOIN");
                let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                let steps = q
                    .query_map([(!all_streams).then_some("s")], |row| row.get::<_, String>(3))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                assert!(!steps.iter().any(|s| s.contains("CORRELATED")), "{steps:?}");
                if all_streams {
                    assert!(steps.iter().any(|s| s.contains("SEARCH t USING AUTOMATIC")), "{steps:?}");
                } else {
                    assert!(steps.iter().any(|s| s.contains("LIST SUBQUERY")), "{steps:?}");
                }
            }
            Ok(())
        })
        .unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_returns_an_interrupted_session_to_its_baseline_tier() {
    let f = Fixture::new();
    let sid = f.create();
    abandon(&f, &sid, "boosted-run");
    let tiers = |svc: &RuntimeService| {
        let items = svc.session_list(json!({})).unwrap()["items"].as_array().unwrap().clone();
        let item = items.into_iter().find(|i| i["session_id"] == sid.as_str()).unwrap();
        (
            item["baseline_tier"].as_str().unwrap().to_owned(),
            item["active_tier"].as_str().unwrap().to_owned(),
            item["state"].as_str().unwrap().to_owned(),
        )
    };
    let (baseline, _, _) = tiers(&f.service);
    let boosted = if baseline == "high" { "low" } else { "high" };
    let sid_w = sid.clone();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("UPDATE session SET state='running',active_tier=?2 WHERE id=?1", (&sid_w, boosted))?;
            Ok(())
        })
        .unwrap();
    assert_eq!(tiers(&f.service), (baseline.clone(), boosted.to_owned(), "running".to_owned()));

    let restored = f.restart();
    assert_eq!(
        tiers(&restored),
        (baseline.clone(), baseline, "idle".to_owned()),
        "a run cut off by a restart must not leave its temporary tier behind"
    );
}
