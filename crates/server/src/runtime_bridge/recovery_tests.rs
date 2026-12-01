use super::*;
use super::w11_review_tests::{Fixture, command};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_reserves_undispatched_input_once_and_does_not_resend_a_claim() {
    let f = Fixture::new();
    let sid = f.create();
    let contents = serde_json::to_vec(&[Block::Text { text: "durable queued input".into() }]).unwrap();
    let content_ref = f.service.store.put_blob(&contents, "application/json").unwrap();
    for input_id in ["maybe-sent", "never-sent"] {
        append_internal_event(&f.service.dispatcher, &sid, "input.enqueued", None, json!({
            "input_id": input_id, "message_id":format!("msg-{input_id}"), "requested_delivery":"queue",
            "content_ref":content_ref, "admission_version":1, "skip_prefetch":true, "device_id":f.admin.id,
        }), None, auth::now_ms()).unwrap();
    }
    append_internal_event(&f.service.dispatcher, &sid, "run.started", Some("dead"), json!({"run_id":"dead"}), None, auth::now_ms()).unwrap();
    append_internal_event(&f.service.dispatcher, &sid, "input.dispatching", Some("dead"), json!({"input_id":"maybe-sent","run_id":"dead","step_id":"dead-step-2","message_id":"msg-maybe-sent","segment_ref":content_ref}), None, auth::now_ms()).unwrap();
    f.service.shutdown().await;
    let restarted = f.restart();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if f.events(&sid, "run.finished").len() == 2 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the never-dispatched input should resume");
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


fn abandon(f: &Fixture, sid: &str, run: &str) -> String {
    append_internal_event(&f.service.dispatcher,sid,"run.started",Some(run),json!({"run_id":run}),None,auth::now_ms()).unwrap();
    let (permission, _, _) = f.service.permissions.request_permission(sid,"orphan","bash",json!([])).unwrap();
    permission
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_retires_runs_and_permissions_once_and_preserves_completed_runs() {
    let f=Fixture::new(); let sid=f.create();
    append_internal_event(&f.service.dispatcher,&sid,"run.started",Some("done"),json!({"run_id":"done"}),None,auth::now_ms()).unwrap();
    append_internal_event(&f.service.dispatcher,&sid,"run.finished",Some("done"),json!({"status":"succeeded"}),None,auth::now_ms()).unwrap();
    // The durable run table enforces one active parent run per session.
    let permission=abandon(&f,&sid,"old-run");
    let restored=f.restart();
    let finished=f.events(&sid,"run.finished");
    assert_eq!(finished.len(),2);
    assert_eq!(finished[1]["status"],"cancelled");
    assert_eq!(finished[1]["reason"],"宿主重启中断，可重试");
    f.service.store.read_with(|c| {
        assert_eq!(c.query_row("SELECT state FROM run WHERE id='old-run'", [], |r| r.get::<_,String>(0))?, "cancelled");
        assert_eq!(c.query_row("SELECT count(*) FROM usage WHERE run_id IN ('old-run','done') AND source='unknown'", [], |r| r.get::<_,i64>(0))?, 2);
        Ok(())
    }).unwrap();
    let resolved=f.events(&sid,"permission.resolved");
    assert_eq!(resolved.len(),1); assert_eq!(resolved[0]["permission_id"],permission);
    let seq=f.seq(&sid); let _again=f.restart(); assert_eq!(seq,f.seq(&sid));
    assert!(restored.permissions.entries.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_without_actor_repairs_residual_state_even_when_backend_cannot_be_loaded() {
    let f=Fixture::new(); let sid=f.create(); let permission=abandon(&f,&sid,"old-run");
    let previous=f.service.sessions.lock().unwrap().remove(&sid).unwrap();
    previous.handle.shutdown().await.unwrap();
    f.service.store.write_with(|tx,_| {tx.execute("DELETE FROM tier_binding",[])?;Ok(())}).unwrap();
    for id in ["stop-once","stop-again"] {
        let reply=f.service.turn_interrupt(&f.admin,command(id,json!({"session_id":sid,"run_id":"old-run"}))).await.unwrap();
        assert_eq!(reply["status"],"already_terminal");
    }
    assert_eq!(f.events(&sid,"run.finished").len(),1);
    assert_eq!(f.events(&sid,"permission.resolved").len(),1);
    assert!(f.service.sessions.lock().unwrap().is_empty());
    let late=f.service.permission_reply(&f.admin,command("late",json!({"permission_id":permission,"decision":"once"}))).unwrap();
    assert_eq!(late["status"],"already_resolved");
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn restarted_claude_bridge_approval_continues_and_stop_retires_blocked_approval() {
    let mut f=Fixture::new();let sid=f.create();abandon(&f,&sid,"before-restart");f.service=f.restart();
    let script=f._dir.path().join("approval-bridge.mjs");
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
    let bridge=Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig{bridge_script:Some(script),rpc_timeout:Duration::from_secs(3),shutdown_timeout:Duration::from_millis(50),auto_strip_tail_on_idle:false,..Default::default()}));
    bridge.startup_self_check().await;f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry{id:"test".into(),kind:"claude-bridge".into(),base_url:"cli://fixture".into(),models:vec!["one".into()],has_key:true,provider:None});
    for (index,prompt) in [(1,"APPROVE"),(2,"STOP_BLOCKED")] {
        f.service.turn_send(&f.admin,command(&format!("new-{index}"),json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":prompt}]}))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10),async {while f.events(&sid,"permission.requested").len()<index+1 {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
        let permission=f.events(&sid,"permission.requested").last().unwrap()["permission_id"].clone();
        if index==1 {
            f.service.permission_reply(&f.admin,command("allow-new",json!({"permission_id":permission,"decision":"once"}))).unwrap();
        } else {
            let run=f.events(&sid,"run.started").last().unwrap()["run_id"].clone();
            f.service.turn_interrupt(&f.admin,command("stop-blocked",json!({"session_id":sid,"run_id":run}))).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(10),async {while f.events(&sid,"run.finished").len()<index+1 {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
        assert_eq!(f.events(&sid,"run.finished").last().unwrap()["status"],if index==1 {"succeeded"} else {"cancelled"});
        assert!(f.events(&sid,"permission.resolved").iter().any(|p|p["permission_id"]==permission));
    }
    assert!(f.events(&sid,"message.finalized").iter().any(|m|m["text"]=="APPROVAL_OK"));
    bridge.shutdown(Duration::from_millis(100)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn part_compaction_preserves_history_resume_and_startup_watermark() {
    use harness_store::part_compaction as parts;
    use crate::replay::{Cursor, Subscribe};
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let dispatcher = &f.service.dispatcher;
    let append = |run: &str, kind: &str, data: Value| {
        append_internal_event(dispatcher, &sid, kind, Some(run), data, None, auth::now_ms()).unwrap()
    };
    let chunk = |run: &str, text: &str| append(run,"message.part",json!({"message_id":run,"kind":"text","text":text}));
    let rows = |run:&str| store.read_with(|c| Ok(c.query_row("SELECT count(*) FROM event WHERE run_id=?1 AND type='message.part'",[run],|r|r.get::<_,usize>(0))?)).unwrap();
    // Create a genuinely old start, then mark the same watermark migration 13 would record.
    append("old","run.started",json!({"run_id":"old"}));
    store.write_with(|tx,_| {tx.execute("UPDATE meta SET value_json=(SELECT CAST(seq AS TEXT) FROM sqlite_sequence WHERE name='event') WHERE key='part_compaction_start'",[])?;Ok(())}).unwrap();
    chunk("old","旧"); chunk("old","🧭");
    append("old","run.finished",json!({"status":"succeeded"}));
    append("error","run.started",json!({"run_id":"error"}));
    let values = ["中","文🙂","é","尾"];
    let seqs:Vec<_>=values.iter().map(|text|chunk("error",text)).collect();
    append("error","message.finalized",json!({"role":"assistant","message_id":"error","text":values.concat()}));
    append("error","run.finished",json!({"status":"failed"}));
    append("next","run.started",json!({"run_id":"next"}));
    chunk("next","仍"); chunk("next","在跑");
    let snapshot=store.list_events(&sid,0,u32::MAX).unwrap();
    let request = |mode:&str, cursor| Subscribe {session_ids:vec![sid.clone()],include_global:false,mode:mode.into(),cursor};
    let key=dispatcher.begin(&f.admin, request("baseline",None)).unwrap().subscription.key;
    let gseq = |seq| snapshot.iter().find(|e|e.seq==seq).unwrap().gseq;
    let mut expected=Vec::new();
    for after in seqs[0]-1..=seqs[3] {
        for before in seqs[0]..=seqs[3]+1 {
            for limit in [1, 2, 32] {
                expected.push((after,before,limit,dispatcher.history_page(&sid,after,Some(before),limit).unwrap()));
            }
        }
    }
    let resumed_text = |seq| {
        let cursor=Cursor { subscription_key:key.clone(),log_epoch:dispatcher.log_epoch.clone(),gseq:gseq(seq).to_string() };
        let replay=dispatcher.begin(&f.admin,request("resume",Some(cursor))).unwrap();
        replay.notifications.iter().filter_map(|frame| {
            let e=&frame["params"];
            assert!(e.get("part_boundaries").is_none());
            if e["type"] != "message.part" || e["run_id"] != "error" {return None;}
            assert!(e["data"].get("coalesced_from_gseq").is_none());
            Some(e["data"]["text"].as_str().unwrap().to_owned())
        }).collect::<Vec<_>>()
    };
    let before:Vec<_>=seqs.iter().map(|&seq|resumed_text(seq)).collect();
    let complete=dispatcher.history_page(&sid,0,None,32).unwrap();
    persistence::compact_turn_parts(dispatcher,&sid,"error").unwrap();
    assert_eq!(rows("error"),1);
    assert_eq!(dispatcher.history_page(&sid,0,None,32).unwrap(),complete);
    assert_eq!(rows("next"),2);
    assert_eq!(store.list_events(&sid,0,u32::MAX).unwrap(),snapshot);
    for (after,before,limit,page) in expected {assert_eq!(dispatcher.history_page(&sid,after,Some(before),limit).unwrap(),page,"{after}/{before}/{limit}");}
    for (i,&seq) in seqs.iter().enumerate() {
        assert_eq!(resumed_text(seq),before[i]);
        let prefix=values[..=i].concat();
        assert_eq!(prefix + &before[i].concat(),values.concat());
    }
    let old:Vec<_>=snapshot.into_iter().filter(|e|e.run_id.as_ref().is_some_and(|r|r.as_str()=="old")).collect();
    let restored=f.restart();
    assert_eq!(rows("old"),2);
    assert_eq!(rows("next"),1);
    assert!(restored.store.read_with(parts::pending_runs).unwrap().is_empty());
    let after=store.list_events(&sid,0,u32::MAX).unwrap();
    assert_eq!(after.iter().filter(|e|e.run_id.as_ref().is_some_and(|r|r.as_str()=="old")).cloned().collect::<Vec<_>>(),old);
    assert!(after.iter().any(|e|e.run_id.as_ref().is_some_and(|r|r.as_str()=="next") && e.event_type=="run.finished" && e.payload_json["status"]=="cancelled"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_terminal_is_visible_with_compaction_or_a_preserved_retry_marker() {
    let f=Fixture::new();
    let sid=f.create();
    let store=&f.service.store;
    let dispatcher=&f.service.dispatcher;
    let seed=|run:&str| {
        append_internal_event(dispatcher,&sid,"run.started",Some(run),json!({"run_id":run}),None,auth::now_ms()).unwrap();
        for text in ["中","🙂"] { append_internal_event(dispatcher,&sid,"message.part",Some(run),json!({"message_id":run,"text":text}),None,auth::now_ms()).unwrap(); }
    };
    let finish=|run:&str| persistence::persist_terminal(dispatcher,&sid,run,&[PersistentEvent::RunFinished {
        run_id:RunId::new(run),status:RunStatus::Cancelled,reason:"test".into(),pending_input_ids:vec![],reverted_to_baseline_tier:None,usage:None,
    }]).unwrap();
    let state=|run:&str| store.read_with(|c| Ok(c.query_row("SELECT sum(type='message.part'),sum(type='run.finished'),(SELECT count(*) FROM part_compaction_pending WHERE run_id=?1) FROM event WHERE run_id=?1",[run],|r|Ok((r.get::<_,usize>(0)?,r.get::<_,usize>(1)?,r.get::<_,usize>(2)?)))?)).unwrap();
    seed("success");
    finish("success");
    assert_eq!(state("success"),(1,1,0));
    seed("retry");
    store.write_with(|tx,_|{tx.execute_batch("CREATE TRIGGER fail_compaction BEFORE DELETE ON event WHEN old.type='message.part' BEGIN SELECT RAISE(ABORT,'injected failure'); END;")?;Ok(())}).unwrap();
    finish("retry");
    assert_eq!(state("retry"),(2,1,1));
    store.write_with(|tx,_|{tx.execute_batch("DROP TRIGGER fail_compaction")?;Ok(())}).unwrap();
    let _restored=f.restart();
    assert_eq!(state("retry"),(1,1,0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_terminal_survives_a_compaction_that_rolls_back_the_outer_transaction() {
    let f = Fixture::new();
    let sid = f.create();
    let store = &f.service.store;
    let dispatcher = &f.service.dispatcher;
    let run = "rollback";
    append_internal_event(dispatcher, &sid, "run.started", Some(run), json!({"run_id":run}), None, auth::now_ms()).unwrap();
    for text in ["中", "🙂"] {
        append_internal_event(dispatcher, &sid, "message.part", Some(run), json!({"message_id":run,"text":text}), None, auth::now_ms()).unwrap();
    }
    let before = store.list_events(&sid, 0, u32::MAX).unwrap();
    store.write_with(|tx, _| {
        tx.execute_batch("CREATE TRIGGER rollback_compaction BEFORE DELETE ON event WHEN old.type='message.part' BEGIN SELECT RAISE(ROLLBACK,'injected transaction rollback'); END;")?;
        Ok(())
    }).unwrap();
    persistence::persist_terminal(dispatcher, &sid, run, &[PersistentEvent::RunFinished {
        run_id: RunId::new(run), status: RunStatus::Cancelled, reason: "test rollback".into(),
        pending_input_ids: vec![], reverted_to_baseline_tier: None, usage: None,
    }]).unwrap();
    let after = store.list_events(&sid, 0, u32::MAX).unwrap();
    assert_eq!(&after[..before.len()], &before);
    assert_eq!(after.len(), before.len() + 1);
    let terminal = after.last().unwrap();
    assert_eq!(terminal.event_type, "run.finished");
    assert_eq!(terminal.seq, before.last().unwrap().seq + 1);
    assert_eq!(terminal.payload_json["status"], "cancelled");
    assert_eq!(terminal.payload_json["reason"], "test rollback");
    assert_eq!(store.read_with(harness_store::part_compaction::pending_runs).unwrap(), vec![(sid.clone(), run.into())]);
    let physical = store.read_with(|c| Ok(c.query_row("SELECT count(*), count(part_boundaries) FROM event WHERE run_id=?1 AND type='message.part'", [run], |row| Ok((row.get::<_,usize>(0)?, row.get::<_,usize>(1)?)))?)).unwrap();
    assert_eq!(physical, (2, 0));
}

