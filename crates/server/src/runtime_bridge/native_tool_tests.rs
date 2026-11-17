use super::*;
use super::w11_review_tests::{Fixture,command};

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn native_mcp_two_exit3_failures_escalate_without_reexecution() {
 let f=Fixture::new();
 let sid=f.service.session_create(&f.admin,command("low",json!({"workspace_id":"isolated","baseline_tier":"low","policy_id":"auto_approve","features_override":{"anti_slump_mode":"borrow"}}))).unwrap()["session_id"].as_str().unwrap().to_owned();
 let script=f._dir.path().join("native-tools.mjs");
 std::fs::write(&script,r#"
import readline from 'node:readline';const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',async line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});if(r.op!=='send_turn')return;
 const env=Object.values(p.mcp_servers)[0].env;
 globalThis.round=(globalThis.round??0)+1;
 if(globalThis.round>1&&p.prompt==='two failure probes')throw Error('must not replay original request');
 for(let n=0;n<(globalThis.round===1?2:0);n++) {
 const res=await fetch(env.HARNESS_MCP_ENDPOINT,{method:'POST',headers:{'Content-Type':'application/json','X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN},body:JSON.stringify({call_id:'native-'+n,tool:'bash',arguments:{cmd:'exit 3',rationale:'Run explicitly requested failure probe'}})});
 if(!(await res.json()).output.includes('3'))throw Error('failure did not execute');
 }
 const data={type:'assistant',session_id:'native-tools',uuid:'anchor',message:{content:[{type:'text',text:'two failures completed'}]}};
 emit({type:'event',event:'stream_message',data});emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:'two failures completed'}});
 emit({type:'event',event:'turn_completed',data:{session_id:'native-tools',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
 let bridge=Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig{bridge_script:Some(script),auto_strip_tail_on_idle:false,..Default::default()}));
 bridge.startup_self_check().await;f.service.registry.set_claude_bridge(bridge.clone());
 f.service.registry.register(ProviderEntry{id:"test".into(),kind:"claude-bridge".into(),base_url:"cli://fixture".into(),models:vec!["one".into()],has_key:true,provider:None});
 f.service.turn_send(&f.admin,command("failures",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"two failure probes"}]}))).await.unwrap();
 f.finalized(&sid).await;
 assert_eq!(f.events(&sid,"tool.state").iter().filter(|e|e["state"]!="running").count(),2,"native tools must execute exactly once; terminal={:?}",f.events(&sid,"run.finished"));
 assert!(!f.events(&sid,"effort.changed").iter().any(|e|e["reason"]=="SLUMP_GUARD_ESCALATED"));
 assert!(f.events(&sid,"provider.warning").iter().any(|e|e["code"]=="SLUMP_GUARD_QUEUED"));
 f.service.turn_send(&f.admin,command("next",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Review the two intentional failures, no tools."}]}))).await.unwrap();
 tokio::time::timeout(Duration::from_secs(10),async{while f.events(&sid,"run.finished").len()<2{tokio::time::sleep(Duration::from_millis(20)).await;}}).await.unwrap();
 let started=f.events(&sid,"run.started");assert_eq!(started[0]["tier"],"low");assert_eq!(started[1]["tier"],"med");
 assert_eq!(f.events(&sid,"tool.state").iter().filter(|e|e["state"]!="running").count(),2);
 let order:Vec<String>=f.service.store.read_with(|c|{let mut q=c.prepare("SELECT type FROM event WHERE stream_id=?1 AND (type='effort.changed' OR type='run.started') ORDER BY gseq")?;let rows=q.query_map([&sid],|r|r.get(0))?;Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)}).unwrap();
 assert_eq!(order,vec!["run.started","effort.changed","run.started","effort.changed"]);
 bridge.shutdown(Duration::from_millis(100)).await;
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn native_write_sets_checkpoint_applied_writes() {
 let f=Fixture::new();let sid=f.create();
 let runner=f.service.sessions.lock().unwrap()[&sid].tool_runner.clone();
 f.service.registry.agy_mcp.register_session(&sid,f._dir.path().to_owned(),runner);
 let result=harness_runtime::actor::ToolExecResult {applied_file_changes:1,preflight_status:Some(PreflightCompileStatus::Skipped),..harness_runtime::actor::ToolExecResult::ok_readonly("written")};
 f.service.registry.agy_mcp.record_completed_for_test(&sid,CallId::new("write"),"write".into(),result);
 f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:"written".into()}]);
 f.service.turn_send(&f.admin,command("written",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"record native write"}]}))).await.unwrap();
 f.finalized(&sid).await;
 let count:i64=f.service.store.read_with(|c|Ok(c.query_row("SELECT count(*) FROM checkpoint WHERE session_id=?1 AND has_applied_writes=1",[&sid],|r|r.get(0))?)).unwrap();
 assert_eq!(count,1);
 for e in f.events(&sid,"preflight.checked") {assert_eq!(e["tier1_syntax_passed"],false);assert_eq!(e["tier2_compile_status"],"skipped");}
}
