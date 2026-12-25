//! A child on the Claude bridge changes to a new window or model and keeps its results.

use super::*;

/// `mode` is what happens to the child: "blocked" by a safeguard, "rollovers" until there are none left, or "unanswered",
/// a request for a window that nobody decides about.
async fn start_claude_child_window_fixture(f: &Fixture, mode: &str) -> (Arc<ClaudeBridge>, String) {
    let script = f._dir.path().join("claude-child-window.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import fs from 'node:fs';
import readline from 'node:readline';
const catalogFile = new URL('./parent-catalog', import.meta.url);
const emit = x => console.log(JSON.stringify(x));
const mode = '__MODE__';
let round = 0, live;
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    live = p.session_id;
    emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
    return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const env = p.mcp_servers.harness.env, config = p.context_handoff;
  assert.ok(config, 'Claude child must use the same SDK window controller as the parent');
  const headers = {'content-type':'application/json','x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
    'x-harness-window-nonce':config.nonce,'x-harness-mcp-catalog':config.catalog_id};
  const post = async (url, body) => {
    const res = await fetch(url, {method:'POST',headers,body:JSON.stringify(body)});
    const data = await res.json();
    assert.ok(res.ok, JSON.stringify(data));
    return data;
  };
  const control = (op, args) => post(config.endpoint, {op,...args});
  const tool = (tool, args) => post(env.HARNESS_MCP_ENDPOINT, {tool,arguments:args});
  const observe = (native, tokens, request) => control('observe', {native,request,tokens});
  const ledger = async (task_id, text) => {
    const result = await tool('ledger_append', {task_id,title:task_id,status:'in_progress',text,next_step:'continue after ' + text});
    assert.ok(!result.is_error, JSON.stringify(result));
    return JSON.parse(result.output).seq;
  };
  const frame = (native, text, uuid) => emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid,message:{content:[{type:'text',text}]}}});
  let native, text, exhausted = false;
  await control('enabled');
  if (mode === 'blocked' && config.on_resume) {
    if (!config.safety_switch) {
      native = 'child-blocked';
      await observe(native, 1024, 'before-block');
      const result = await tool('read', {path:'rollover.txt'});
      assert.match(result.output, /RECENT_TOOL_EVIDENCE/);
      await ledger('child-only', 'READ_COMPLETED');
      await control('complete', {normal:false});
      emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:true,result_text:'safeguards flagged this message'}});
      emit({type:'event',event:'state_changed',data:{to:'Idle'}});
      return;
    }
    const plan = await control('prepare_safety', {native:'child-blocked'});
    assert.equal(plan.switch, true, JSON.stringify(plan));
    assert.match(plan.prompt, /READ_COMPLETED/);
    assert.match(plan.prompt, /RECENT_TOOL_EVIDENCE/);
    native = 'child-retried';
    assert.equal((await control('commit', {native, token:plan.token, system_prompt:p.system_prompt})).committed, true);
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id:'child-blocked'}});
    await observe(native, 1024, 'after-block');
    text = 'CONTINUED_AFTER_HANDOFF';
  } else if (!/FORKED_READONLY|FOLLOW_UP/.test(String(p.prompt))) {
    native = 'parent-native';
    await observe(native, 1024, 'p-' + ++round);
    const resume = String(p.prompt).match(/^RESUME:(.+)$/);
    if (!resume) {
      const tools = (await (await fetch(env.HARNESS_MCP_ENDPOINT, {headers})).json()).tools;
      const budget = tools.find(t => t.name === 'subagent').inputSchema.properties.max_rollovers;
      assert.deepEqual([budget.type, budget.minimum, budget.default, budget.maximum], ['integer', 0, 12, undefined]);
      fs.writeFileSync(catalogFile, JSON.stringify({id:config.catalog_id, system:p.system_prompt}));
      await ledger('parent-only', 'PARENT_LEDGER_ONLY');
    }
    const delegated = await tool('subagent', resume
      ? {resume:resume[1],brief:'FOLLOW_UP',background:false}
      : {context:'fork',brief:'FORKED_READONLY',allow_write:false,max_rollovers:4,background:false});
    text = delegated.output;
  } else if (String(p.prompt).includes('FOLLOW_UP')) {
    // Only the persisted restore ID is available when no keeper owns a process.
    assert.equal(live, 'child-native-5');
    fs.writeFileSync(new URL('./resume-window-options', import.meta.url), JSON.stringify({tokens:config.resume_input_tokens}));
    assert.match(String(p.prompt), /Last time it was stopped by the limit of windows/);
    native = live;
    // The exhausted window is far past the force line: it must switch before the first request.
    const early = await control('prepare_resume', {native});
    assert.equal(early.switch, true, JSON.stringify(early));
    assert.match(early.prompt, /FOLLOW_UP/);
    assert.match(early.prompt, /CHILD_LEDGER_5/);
    assert.match(early.prompt, /Earlier conversation of this subagent[^]*FORKED_READONLY/);
    native = 'child-native-resumed';
    assert.equal((await control('commit', {native, token:early.token, system_prompt:p.system_prompt})).committed, true);
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id:live}});
    await observe(native, 1024, 'child-resume');
    assert.deepEqual(await control('prepare_resume', {native}), {switch:false});
    const notes = await tool('ledger_read', {task_id:'child-only'});
    assert.match(notes.output, /CHILD_LEDGER_5/);
    assert.equal(JSON.parse((await tool('context', {action:'status'})).output).rollovers, undefined);
    await ledger('child-only', 'CHILD_LEDGER_FOLLOWUP');
    frame(native, 'STALE_RESUME_WINDOW', 'old-resume-text');
    assert.match((await tool('context', {action:'new'})).output, /requested/);
    const plan = await control('prepare', {native});
    assert.equal(plan.switch, true, JSON.stringify(plan));
    const previous_session_id = native;
    native = 'child-native-6';
    assert.equal((await control('commit', {native, token:plan.token, system_prompt:p.system_prompt})).committed, true);
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id}});
    await observe(native, 1024, 'follow-up-new-window');
    text = 'RESUMED_FROM_LATEST_WINDOW';
  } else if (mode === 'unanswered') {
    native = 'child-native-1';
    await observe(native, 1024, 'start');
    await ledger('child-only', 'HALF_DONE');
    assert.match((await tool('context', {action:'new'})).output, /requested/);
    text = 'The next window goes on.';
  } else {
    const parent = JSON.parse(fs.readFileSync(catalogFile, 'utf8'));
    assert.equal(config.catalog_id, parent.id, 'fork pins the parent SDK catalog verbatim');
    assert.equal(p.system_prompt, parent.system, 'fork preserves the parent system prefix');
    const notes = await tool('ledger_read', {});
    assert.doesNotMatch(notes.output, /PARENT_LEDGER_ONLY/);
    assert.equal((await fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST',headers,
      body:JSON.stringify({tool:'write',arguments:{path:'blocked.txt',content:'no'}})})).status, 400);
    native = 'child-native-1';
    for (let n = 1; n <= 5; ++n) {
      await observe(native, 1024, 'start-' + n);
      const status = JSON.parse((await tool('context', {action:'status'})).output);
      // Remaining rollovers stay hidden until the hard cap is near.
      assert.equal(status.rollovers, n > 2 ? n - 1 : undefined);
      assert.equal(status.max_rollovers, n > 2 ? 4 : undefined);
      const seq = await ledger('child-only', 'CHILD_LEDGER_' + n);
      const history = await tool('history', {action:'read',seq});
      assert.equal(JSON.parse(history.output).records[0].original.task_id, 'child-only');
      frame(native, n === 5 ? 'LATEST_WINDOW_TEXT' : 'STALE_WINDOW_' + n, 'child-text-' + n);
      if (n < 5) {
        assert.match((await tool('context', {action:'new'})).output, /requested/);
        const plan = await control('prepare', {native});
        assert.equal(plan.switch, true, JSON.stringify(plan));
        assert.match(plan.prompt, /FORKED_READONLY/);
        const previous_session_id = native;
        native = 'child-native-' + (n + 1);
        assert.equal((await control('commit', {native, token:plan.token, system_prompt:p.system_prompt})).committed, true);
        emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id}});
      } else {
        assert.equal((await control('prepare', {native})).budget_exhausted, undefined);
        await observe(native, 10_000_000, 'force-after-budget');
        const plan = await control('prepare', {native});
        assert.equal(plan.switch, false);
        assert.equal(plan.budget_exhausted, true);
        exhausted = true;
      }
    }
  }
  if (text) frame(native, text, 'final-' + round);
  await control('complete', {normal:!exhausted});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false,batch_boundary_end:exhausted}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#.replace("__MODE__", mode)).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    for (tier, model) in [("low", "claude-low"), ("med", "claude-med")] {
        f.service.tier_set(&f.admin, command(&format!("claude-window-{tier}"), json!({
            "scope":"machine","tier":tier,"primary":{"provider_id":"cb","model_id":model,"default_thinking":"off"}
        }))).await.unwrap();
    }
    let sid = f.service.session_create(&f.admin, command("claude-window-create", json!({
        "workspace_id":"isolated","baseline_tier":"low","policy_id":"auto_approve",
        "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true,"enable_rationale":false,"tool_surface_mode":"classic_tools"}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service
        .turn_send(
            &f.admin,
            command(
                "claude-window-first",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Delegate test"}]
                }),
            ),
        )
        .await
        .unwrap();
    (bridge, sid)
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_child_safety_switch_preserves_tool_result_and_ledger() {
    let f = Fixture::new();
    std::fs::create_dir_all(f._dir.path().join("data/workspaces/isolated")).unwrap();
    initialize_rollover_file(&f);
    let (bridge, sid) = start_claude_child_window_fixture(&f, "blocked").await;
    let reply = f.finalized(&sid).await;
    assert!(reply["text"].as_str().unwrap().contains("CONTINUED_AFTER_HANDOFF"), "{reply}");
    let started = f.events(&sid, "subagent.started");
    let child = started[0]["child_id"].as_str().unwrap();
    assert_eq!(f.events(child, "context.bridge_handoff").len(), 1);
    assert_eq!(f.events(child, "context.bridge_action").iter().filter(|a| a["name"] == "read").count(), 1);
    assert!(f.events(&sid, "context.bridge_handoff").is_empty());
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

/// The bridge process of an older release can outlive a hot deployment. It ends the turn of the child without a word
/// about the window that the child has asked for.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_whose_new_window_never_came_is_paused_and_its_parent_reads_why() {
    let f = Fixture::new();
    let (bridge, sid) = start_claude_child_window_fixture(&f, "unanswered").await;
    let reply = f.finalized(&sid).await;
    let text = reply["text"].as_str().unwrap();
    assert!(
        text.contains("the window did not come") && text.contains("not finished") && text.contains("HALF_DONE"),
        "{text}"
    );
    let ended = f.events(&sid, "subagent.completed");
    assert_eq!(json!([ended.len(), ended[0]["status"]]), json!([1, "paused"]), "{ended:?}");
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_claude_sdk_fork_rollovers_keep_private_ledger_and_resume_latest() {
    let f = Fixture::new();
    let (bridge, sid) = start_claude_child_window_fixture(&f, "rollovers").await;
    let reply = f.finalized(&sid).await;
    let text = reply["text"].as_str().unwrap();
    assert!(
        text.contains("the subagent has used up its windows (4)")
            && text.contains("LATEST_WINDOW_TEXT")
            && text.contains("CHILD_LEDGER_5"),
        "{text}"
    );
    assert!(!text.contains("STALE_WINDOW_") && !text.contains("PARENT_LEDGER_ONLY"), "{text}");
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let notes = |id: &str| {
        f.service
            .store
            .read_with(|c| {
                let mut q =
                    c.prepare("SELECT content FROM ledger_note WHERE session_id=?1 ORDER BY created_at_ms,rowid")?;
                let rows = q.query_map([id], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .unwrap()
    };
    let parent_notes = notes(&sid);
    assert_eq!(parent_notes.len(), 1);
    assert!(parent_notes[0].contains("PARENT_LEDGER_ONLY"));
    let child_notes = notes(&child);
    assert_eq!(child_notes.len(), 5, "{child_notes:?}");
    assert!(child_notes.iter().all(|n| n.contains("CHILD_LEDGER_") && !n.contains("PARENT_LEDGER_ONLY")));
    assert!(f.events(&sid, "context.bridge_handoff").is_empty());
    assert_eq!(f.events(&child, "context.bridge_handoff").len(), 4);
    let budget_events = f.events(&child, "context.bridge_handoff_budget_exhausted");
    assert_eq!(budget_events.len(), 1);
    assert_eq!(budget_events[0]["request"], "force-after-budget");
    assert_eq!(budget_events[0]["native"], "child-native-5");
    assert_eq!(budget_events[0]["rollovers"], 4);
    assert!(f.service.registry.bridge_mcp().session_env(&child).is_err());
    assert_eq!(
        load_backend_resume(&f.service.store, "claude-bridge", &child).unwrap().as_deref(),
        Some("child-native-5")
    );

    f.service
        .turn_send(
            &f.admin,
            command(
                "claude-window-resume",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":format!("RESUME:{child}")}]
                }),
            ),
        )
        .await
        .unwrap();
    f.runs_finish(&sid, 2).await;
    let options: Value =
        serde_json::from_slice(&std::fs::read(f._dir.path().join("resume-window-options")).unwrap()).unwrap();
    assert_eq!(options["tokens"], 10_000_000, "host must avoid transcript sampling on SDK resume");
    let messages = f.events(&sid, "message.finalized");
    assert!(
        messages.iter().any(|e| e["text"].as_str().is_some_and(|s| s.starts_with("RESUMED_FROM_LATEST_WINDOW")
            && s.contains(&child)
            && !s.contains("STALE_RESUME_WINDOW")
            && !s.contains("subagent_resume_fallback"))),
        "parent output: {:?}",
        messages.last().map(|e| &e["text"])
    );
    assert_eq!(f.events(&child, "context.bridge_handoff").len(), 6);
    assert_eq!(
        load_backend_resume(&f.service.store, "claude-bridge", &child).unwrap().as_deref(),
        Some("child-native-6")
    );
    assert_eq!(notes(&sid), parent_notes);
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}
