//! Context windows of a session on the Claude bridge.

use super::test_support::{command, until, Fixture};
use super::*;
use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_claude_handoff_prefix_survives_resume_and_bridge_restart() {
    let f = Fixture::new();
    let script = f._dir.path().join("prefix-claude.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit=x=>console.log(JSON.stringify(x));
let initPrefix;
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){
   initPrefix=p.system_prompt;
   emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;
 }
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
 if(r.op!=='send_turn')return;
 const text=JSON.stringify({native:p.session_id,initPrefix,turnPrefix:p.system_prompt});
 emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:p.session_id,uuid:'anchor-'+p.prompt,message:{content:[{type:'text',text}]}}});
 emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:text}});
 emit({type:'event',event:'turn_completed',data:{session_id:p.session_id,is_error:false}});
 emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    let prefix = "Prefix bytes \n\n固定　\n";
    let key = format!("provider_resume:claude-bridge:{sid}");
    let value = json!({"native_ref":"new-native","system_prompt":prefix}).to_string();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2)", (key, value))?;
            Ok(())
        })
        .unwrap();
    let mut service = f.service.clone();
    for n in 1..=3 {
        if n == 3 {
            bridge.close_session(&sid);
            service = f.restart();
        }
        service
            .turn_send(
                &f.admin,
                command(
                    &format!("prefix-resume-{n}"),
                    json!({"session_id":sid,"skip_prefetch":true,
            "content":[{"type":"text","text":format!("prefix resume {n}")}]}),
                ),
            )
            .await
            .unwrap();
        until("the turn to finish", || f.events(&sid, "run.finished").len() >= n).await;
        assert_eq!(f.events(&sid, "run.finished").last().unwrap()["status"], "succeeded");
        let finalized = f.events(&sid, "message.finalized");
        let text = finalized.iter().rev().find(|m| m["role"] == "assistant").unwrap()["text"].as_str().unwrap();
        let observed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(observed, json!({"native":"new-native","initPrefix":prefix,"turnPrefix":prefix}));
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_finished_turn_wakes_once_in_a_fresh_native_window() {
    use crate::agy_mcp::window::AUTO_WAKE_KIND;
    let f = Fixture::new();
    let script = f._dir.path().join("auto-handoff-fixture.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
let round = 0;
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const config = p.context_handoff;
  const env = p.mcp_servers.harness.env;
  const headers = {'content-type':'application/json','x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
'x-harness-window-nonce':config.nonce,'x-harness-mcp-catalog':config.catalog_id};
  const post = async (url, data) => {
const res = await fetch(url, {method:'POST',headers,body:JSON.stringify(data)});
const reply = await res.json();
assert.ok(res.ok, JSON.stringify(reply));
return reply;
  };
  const control = (op, rest) => post(config.endpoint, {op,...rest});
  await control('enabled');
  let native = 'old-native', text = '可以在这里换窗';
  if (++round === 1) {
assert.equal(config.after_turn, false);
await control('observe', {native,request:'request-in-old-window',tokens:180000});
const ledger = await post(env.HARNESS_MCP_ENDPOINT, {tool:'ledger_append',arguments:{
  task_id:'task',title:'Implement handoff',status:'in_progress',text:'Implementation complete',next_step:'Run HANDOFF_ONLY_TESTS'}});
assert.equal(ledger.is_error,false,JSON.stringify(ledger));
  } else {
assert.equal(round, 2);
assert.equal(config.after_turn, true);
const plan = await control('prepare_auto');
assert.equal(plan.switch, true, JSON.stringify(plan));
assert.equal(plan.old, native);
assert.match(plan.prompt, /已换窗.*只做.*next_step.*不要重做/s);
assert.match(plan.prompt, /Run HANDOFF_ONLY_TESTS/);
const previous_session_id = native;
native = 'new-native';
const first_sdk_request = { text_utf8_bytes: Buffer.byteLength(plan.prompt), image_count: 0,
  ignored: 'not persisted' };
assert.equal((await control('commit', {native,token:plan.token,system_prompt:p.system_prompt,first_sdk_request})).committed, true);
assert.equal((await control('commit', {native,token:plan.token,first_sdk_request: {text_utf8_bytes:0}})).committed, true);
emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id}});
await control('observe', {native,request:'request-in-new-window',tokens:4000});
text = 'Ran HANDOFF_ONLY_TESTS once from the ledger.';
  }
  await control('complete', {normal:true});
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid:'anchor-'+round,message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'stream_message',data:{type:'result',session_id:native,is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.service.session_create(&f.admin, command("auto-handoff-session", json!({
        "workspace_id":"isolated", "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service.turn_send(&f.admin, command("auto-handoff-turn", json!({
        "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Implement handoff and run HANDOFF_ONLY_TESTS."}]
    }))).await.unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let runs = f.events(&sid, "run.finished");
            if runs.len() == 2 || runs.iter().any(|run| run["status"] != "succeeded") {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "runs={:?} reminders={:?} handoff={:?}",
            f.events(&sid, "run.finished"),
            f.events(&sid, "context.bridge_auto_handoff_planned"),
            f.events(&sid, "context.bridge_handoff_failed")
        )
    });
    assert_eq!(finished.len(), 2, "{finished:?}");
    assert!(finished.iter().all(|run| run["status"] == "succeeded"), "{finished:?}");
    let switches = f.events(&sid, "context.bridge_handoff");
    assert_eq!(switches.len(), 1);
    assert_eq!(switches[0]["old_native_session"], "old-native");
    assert_eq!(switches[0]["new_native_session"], "new-native");
    let metrics = switches[0]["first_sdk_request"].as_object().expect("numeric SDK telemetry");
    assert!(metrics.values().all(Value::is_u64));
    assert_eq!(metrics.len(), 10);
    assert_eq!(metrics["switch_mode"], 2);
    assert_eq!(metrics["image_count"], 0);
    assert_eq!(metrics["resume_history_bytes"], 0);
    assert_eq!(
        metrics["text_utf8_bytes"].as_u64().unwrap(),
        [
            "intro_bytes",
            "request_bytes",
            "tower_bytes",
            "ledger_bytes",
            "anchors_bytes",
            "actions_bytes",
            "resume_history_bytes",
        ]
        .into_iter()
        .map(|key| metrics[key].as_u64().unwrap())
        .sum::<u64>()
    );
    assert_eq!(f.events(&sid, "context.bridge_auto_handoff_planned").len(), 1);
    assert_eq!(
        f.events(&sid, "input.enqueued").iter().filter(|e| e["notification"]["kind"] == AUTO_WAKE_KIND).count(),
        1
    );
    assert!(f
        .events(&sid, "message.finalized")
        .iter()
        .any(|e| e["text"] == "Ran HANDOFF_ONLY_TESTS once from the ledger."));
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_notification_turn_keeps_the_in_turn_window_controller() {
    use harness_tools::{JobKind, JobState};
    let f = Fixture::new();
    let script = f._dir.path().join("notified-window-fixture.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line', line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
    return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const text = p.context_handoff ? 'window armed' : 'window missing';
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'native',uuid:'anchor',message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'stream_message',data:{type:'result',session_id:'native',is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:'native',is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.service.session_create(&f.admin, command("notified-window-session", json!({
        "workspace_id":"isolated", "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service.ensure_session(&sid).unwrap();
    let jobs = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.gateway.lock().unwrap().jobs().clone();
    let job = jobs.register_job(JobKind::Exec, "notice", CancelToken::default());
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let finalized = f.events(&sid, "message.finalized");
    assert!(finalized.iter().any(|e| e["text"] == "window armed"), "{finalized:?}");
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_explicit_checkpoint_can_rearm_an_authorized_continuation() {
    use crate::agy_mcp::window::AUTO_WAKE_KIND;
    let f = Fixture::new();
    let script = f._dir.path().join("auto-handoff-fixture.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
let round = 0;
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const config = p.context_handoff;
  const env = p.mcp_servers.harness.env;
  const headers = {'content-type':'application/json','x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
'x-harness-window-nonce':config.nonce,'x-harness-mcp-catalog':config.catalog_id};
  const post = async (url, data) => {
const res = await fetch(url, {method:'POST',headers,body:JSON.stringify(data)});
const reply = await res.json();
assert.ok(res.ok, JSON.stringify(reply));
return reply;
  };
  const control = (op, rest) => post(config.endpoint, {op,...rest});
  await control('enabled');
  const native = 'native-' + (++round);
  assert.equal(config.after_turn, round > 1);
  if (round > 1) {
    const plan = await control('prepare_auto');
    assert.equal(plan.switch, true, JSON.stringify(plan));
    assert.equal(plan.old, 'native-' + (round - 1));
    assert.ok(plan.prompt.includes('Verify phase ' + round));
    await control('commit', {native,token:plan.token,system_prompt:p.system_prompt});
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id:plan.old}});
    await control('observe',{native,request:'start-'+round,tokens:8000});
  }
  await control('observe',{native,request:'end-'+round,tokens:180000});
  const tool = async (tool, args) => {
    const reply = await post(env.HARNESS_MCP_ENDPOINT,{tool,arguments:args});
    assert.equal(reply.is_error,false,JSON.stringify(reply));
  };
  if (round === 2) await tool('run_code',{code:'return 1;'});
  if (round < 3) await tool('ledger_append',{task_id:'task',title:'Verify project',status:'in_progress',
    text:'Completed phase '+round,next_step:'Verify phase '+(round+1),continue_after_turn:true});
  const text = 'Phase ' + round + ' verified.';
  await control('complete', {normal:true});
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid:'anchor-'+round,message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'stream_message',data:{type:'result',session_id:native,is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.service.session_create(&f.admin, command("auto-handoff-session", json!({
        "workspace_id":"isolated", "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service
        .turn_send(
            &f.admin,
            command(
                "auto-handoff-turn",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Verify all three phases."}]
                }),
            ),
        )
        .await
        .unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let runs = f.events(&sid, "run.finished");
            if runs.len() == 3 || runs.iter().any(|run| run["status"] != "succeeded") {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "runs={:?} reminders={:?} handoff={:?}",
            f.events(&sid, "run.finished"),
            f.events(&sid, "context.bridge_auto_handoff_planned"),
            f.events(&sid, "context.bridge_handoff_failed")
        )
    });
    assert_eq!(finished.len(), 3, "{finished:?}");
    assert!(finished.iter().all(|run| run["status"] == "succeeded"), "{finished:?}");
    assert_eq!(f.events(&sid, "context.bridge_handoff").len(), 2);
    assert_eq!(f.events(&sid, "context.bridge_auto_handoff_planned").len(), 2);
    assert_eq!(
        f.events(&sid, "input.enqueued").iter().filter(|e| e["notification"]["kind"] == AUTO_WAKE_KIND).count(),
        2
    );
    assert!(f.events(&sid, "message.finalized").iter().any(|e| e["text"] == "Phase 3 verified."));
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_daemon_and_background_subagent_do_not_block_window_handoff() {
    use harness_runtime::ToolRunner;
    use harness_tools::{CancelToken, DaemonStartOptions, JobKind, JobState};

    let f = Fixture::new();
    let sid = f.create();
    let _handle = f.service.ensure_session(&sid).unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();

    // 1. A running session daemon keeps cache keepalive background work active,
    //    but must NOT block Claude window handoff.
    #[cfg(windows)]
    let cmd = "ping -n 30 127.0.0.1 >nul";
    #[cfg(not(windows))]
    let cmd = "sleep 30";
    let status =
        runner.gateway.lock().unwrap().daemon_start("handoff-bg-srv", cmd, DaemonStartOptions::default()).unwrap();
    assert_eq!(status.state, harness_types::events::DaemonState::Running);
    assert!(runner.has_background_work());
    assert!(!runner.blocks_window_handoff());
    assert!(runner.window_handoff_block_reason().is_none());
    let _ = runner.gateway.lock().unwrap().daemon_stop("handoff-bg-srv");
    assert!(!runner.has_background_work());

    // 2. An active background subagent keeps cache keepalive active,
    //    but must NOT block parent window handoff.
    f.service.registry.cache_keepalive.subagents.lock().unwrap().insert(sid.clone(), 1);
    assert!(runner.has_background_work());
    assert!(!runner.blocks_window_handoff());
    assert!(runner.window_handoff_block_reason().is_none());
    f.service.registry.cache_keepalive.subagents.lock().unwrap().remove(&sid);
    assert!(!runner.has_background_work());

    // 3. An unsettled foreground/non-durable job STILL blocks window handoff
    //    and reports the blocking job ID clearly.
    let job_id = runner.jobs.register_foreground_job(JobKind::Exec, "still-running", CancelToken::new());
    assert!(runner.blocks_window_handoff());
    let reason = runner.window_handoff_block_reason().unwrap();
    assert!(reason.contains(job_id.as_str()), "unexpected reason: {reason}");
    runner.jobs.finish_job(&job_id, JobState::Succeeded, Some(0), vec![], None);
    assert!(!runner.blocks_window_handoff());
    assert!(runner.window_handoff_block_reason().is_none());

    f.shutdown().await;
}
