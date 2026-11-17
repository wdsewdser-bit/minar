use super::*;
use super::w11_review_tests::{Fixture, command};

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

