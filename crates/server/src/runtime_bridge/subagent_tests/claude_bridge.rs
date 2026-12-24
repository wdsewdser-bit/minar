//! Children on the Claude bridge, against a scripted bridge process.

use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_subagent_path_works_end_to_end() {
    exercise_claude_bridge_subagent(false, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_background_subagent_wakes_parent_via_mcp() {
    exercise_claude_bridge_subagent(true, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_ultra_team_admits_card_and_binds_evidence() {
    exercise_claude_bridge_subagent(true, true).await;
}

async fn exercise_claude_bridge_subagent(background: bool, team: bool) {
    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("clue.txt"), "CLUE_42").unwrap();
    let script = f._dir.path().join("claude-subagent-mock.mjs");
    std::fs::write(
        &script,
        r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  const team = __TEAM__;
  if (p.model === 'claude-low') {
    if (team !== !!p.team_updates_endpoint) throw Error('wrong team delivery scope at root');
    const prompt = JSON.stringify(p.prompt ?? '');
    if (team && prompt.includes('<task-notification>')) {
      const auth = {'Content-Type':'application/json', 'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN};
      const post = args => fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST', headers:auth,
        body:JSON.stringify({tool:'team',arguments:args})}).then(r=>r.json());
      const board = await post({action:'read'});
      if (!board.ok) throw Error(board.output);
      const card = JSON.parse(board.output).cards[0];
      if (card.card_state !== 'ready_to_verify' || card.job_state !== 'succeeded' || card.artifacts.length !== 1)
        throw Error('finished card was not ready for judgment: '+JSON.stringify(card));
      const decision = await post({action:'decide',question:card.open_questions[0].id,text:'Use the stable fixture'});
      if (!decision.ok) throw Error(decision.output);
      const artifact = await post({action:'read',card:card.label,evidence:card.artifacts[0]});
      if (!artifact.ok || !artifact.output.includes('CLUE_42')) throw Error('owner cannot inspect the cited artifact');
      const accepted = await post({action:'accept',card:card.label,evidence:card.artifacts[0]});
      if (!accepted.ok || !JSON.parse(accepted.output).accepted) throw Error('judgment was not accepted: '+accepted.output);
    }
    const out = prompt.includes('<task-notification>') ? { ok: true, output: 'NOTIFIED:' + prompt } : await (await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-sub-1', tool: 'subagent', arguments: { ...(__BACKGROUND__ ? {} : {background: false}), brief: 'inspect clue.txt', context: 'fresh', allow_write: false, ...(team ? {tier:'med', team_card:{}} : {}) } }),
    })).json();
    const reply = out.ok ? 'PARENT_GOT:' + out.output : 'PARENT_ERR:' + out.output;
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-parent', uuid: 'u1', message: { content: [{ type: 'text', text: reply }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-parent', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    if (env.HARNESS_READONLY !== 'true' || env.HARNESS_DISABLE_SUBAGENT !== 'true') {
      throw new Error('child MCP env missing readonly/disable_subagent');
    }
    // Exercise actual stdio discovery, not only a forged direct HTTP tool call.
    const {spawnSync} = await import('node:child_process');
    const server = p.mcp_servers.harness;
    const discovery = spawnSync(server.command, server.args, {env:{...process.env,...env}, input:JSON.stringify({jsonrpc:'2.0',id:1,method:'tools/list'})+'\n',encoding:'utf8'});
    if(discovery.status !== 0) throw Error(discovery.stderr);
    const listed = JSON.parse(discovery.stdout.trim()).result?.tools;
    const names = ['glob','grep','read','report_blocker','report_safety_block','run_code','session_logs', ...(team ? ['team'] : [])];
    if (team !== !!p.team_updates_endpoint) throw Error('wrong team injection scope');
    if(JSON.stringify(listed?.map(t=>t.name).sort()) !== JSON.stringify(names)) throw Error('child tool table missing: '+discovery.stdout);
    const runTool = listed.find(t => t.name === 'run_code');
    if (!runTool.description.includes('h.session_logs') || runTool.description.includes('h.write') || runTool.inputSchema.properties.squash_transaction) {
      throw Error('invalid readonly run_code schema: '+JSON.stringify(runTool));
    }
    const runCode = async (code) => {
      const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
        method: 'POST',
        headers: {'Content-Type':'application/json', 'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN},
        body: JSON.stringify({tool:'run_code', arguments:{code}}),
      });
      if (res.status !== 200) throw Error('readonly run_code was not dispatched: '+await res.text());
      return res.json();
    };
    for (const code of ["await h.write('never.txt', 'forbidden');", "await h.bash('echo unexpected');", "await h.browser([{action:'snapshot'}]);"]) {
      const denied = await runCode(code);
      if (denied.ok || !denied.is_error || !denied.output.includes('PERMISSION_DENIED')) throw Error('helper not rejected: '+JSON.stringify(denied));
    }
    const readFromCode = await runCode("return (await h.read('clue.txt')).content;");
    if (!readFromCode.ok || JSON.parse(readFromCode.output).value !== 'CLUE_42') throw Error('readonly run_code read failed: '+JSON.stringify(readFromCode));
    const logsFromCode = await runCode("return (await h.session_logs({limit:1})).count;");
    if (!logsFromCode.ok || !Number.isInteger(JSON.parse(logsFromCode.output).value)) throw Error('readonly run_code logs failed: '+JSON.stringify(logsFromCode));
    const readRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-child-r', tool: 'read', arguments: { path: 'clue.txt' } }),
    });
    const readJson = await readRes.json();
    if (team) {
      const auth = {'Content-Type':'application/json', 'X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN};
      const post = args => fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST', headers:auth,
        body:JSON.stringify({tool:'team',arguments:args})}).then(r=>r.json());
      const evidence = readJson.content.find(b => b.text?.startsWith('Evidence handle: '))?.text.split(' ').at(-1);
      if (!evidence) throw Error('read did not publish a host handle');
      if ((await post({action:'post_fact',text:'not bound',evidence:'e999999'})).ok) throw Error('forged evidence accepted');
      const bound = await post({action:'post_fact',text:'fixture interface',evidence});
      if (!bound.ok) throw Error('fact did not bind to admitted card: '+bound.output);
      const question = await post({action:'ask',owner:'owner',text:'Which fixture should be used?'});
      if (!question.ok) throw Error('child could not ask owner: '+question.output);
      if ((await post({action:'accept',evidence})).ok) throw Error('child self-accepted');
      const empty = await fetch(p.team_updates_endpoint, {method:'POST',headers:auth,body:JSON.stringify({op:'offer'})}).then(r=>r.json());
      if (empty.through !== null) throw Error('publisher received its own unmatched fact');
    }
    const blockedWrite = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-child-w', tool: 'write', arguments: { path: 'nope.txt', content: 'x' } }),
    });
    if (blockedWrite.status !== 400) throw new Error('readonly child write must be blocked at MCP boundary');
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-child', uuid: 'u2', message: { content: [{ type: 'text', text: 'CHILD_FOUND:' + readJson.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-child', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#.replace("__BACKGROUND__", if background { "true" } else { "false" })
   .replace("__TEAM__", if team { "true" } else { "false" }),
    )
    .unwrap();

    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("cb-tier-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": {
                            "provider_id": "cb",
                            "model_id": model,
                            "default_thinking": thinking,
                        }
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "cb-create",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "enable_prefetch": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    if team {
        let team_sid = sid.clone();
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",
                    [team_sid],
                )?;
                Ok(())
            })
            .unwrap();
    }
    f.service
        .turn_send(
            &f.admin,
            command("cb-turn", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "delegate via claude-bridge"}]})),
        )
        .await
        .unwrap();
    let fin = f.finalized(&sid).await;
    let text = fin["text"].as_str().unwrap();
    if background {
        assert!(text.contains("PARENT_GOT:子代理已在后台派发") && text.contains("[subagent_id:"), "{text}");
        assert!(!text.contains("CLUE_42"), "{text}");
        let report = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(e) = f
                    .events(&sid, "message.finalized")
                    .into_iter()
                    .find(|e| e["text"].as_str().is_some_and(|text| text.contains("PARENT_GOT:NOTIFIED:")))
                {
                    break e;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        let report = report["text"].as_str().unwrap();
        assert!(report.contains("CHILD_FOUND:") && report.contains("CLUE_42"));
        if team {
            assert!(report.contains("[Team: direct owner]") && report.contains("fixture interface"), "{report}");
        }
    } else {
        assert!(text.contains("PARENT_GOT:CHILD_FOUND:"), "{text}");
        assert!(text.contains("CLUE_42"), "{text}");
    }
    assert!(!ws.join("never.txt").exists());

    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["provider"], "cb");
    assert_eq!(started[0]["model"], "claude-med");
    if team {
        let child = started[0]["child_id"].as_str().unwrap();
        f.service
            .store
            .read_with(|db| {
                let run: String =
                    db.query_row("SELECT team FROM team_cards WHERE child=?1", [child], |row| row.get(0))?;
                let board = harness_store::team::read_root(db, &sid, &run)?;
                let raw = board.to_string();
                assert!(raw.contains("fixture interface") && raw.contains("direct_owner"), "{raw}");
                assert!(!raw.contains("not bound"), "{raw}");
                assert_eq!(board["cards"][0]["card_state"], "accepted");
                assert_eq!(board["cards"][0]["questions"][0]["decision"], "Use the stable fixture");
                Ok(())
            })
            .unwrap();
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_bridge_subagent_child_session_lifecycle_list_readonly_and_cleanup() {
    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("clue.txt"), "CLUE_99").unwrap();
    let script = f._dir.path().join("claude-child-session-mock.mjs");
    std::fs::write(
        &script,
        r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  if (p.model === 'claude-low') {
    const mode = String(p.prompt ?? '').includes('FAIL_CHILD') ? 'fail' : 'ok';
    const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({
        call_id: mode === 'fail' ? 'cb-sub-fail' : 'cb-sub-ok',
        tool: 'subagent',
        arguments: {
          background: false, brief: mode === 'fail' ? 'FAIL_TASK_BRIEF' : 'OK_TASK_BRIEF',
          trigger_reason: mode === 'fail' ? '测试失败子会话' : '测试成功子会话',
          context: 'fresh',
          allow_write: false,
        },
      }),
    });
    const out = await res.json();
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-parent', uuid: 'p-' + mode, message: { content: [{ type: 'text', text: (out.ok ? 'PARENT_OK:' : 'PARENT_ERR:') + out.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-parent', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    const readRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'cb-child-read', tool: 'read', arguments: { path: 'clue.txt' } }),
    });
    const readJson = await readRes.json();
    if (String(p.prompt ?? '').includes('FAIL_TASK_BRIEF')) {
      emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-child-fail', uuid: 'cf-1', message: { content: [
        { type: 'thinking', thinking: 'THINK_PARTIAL' },
        { type: 'text', text: 'PARTIAL_BEFORE_FAIL' },
      ] } } });
      emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-child-fail', is_error: true, result: 'mock child boom' } });
      emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
      return;
    }
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'cb-child-ok', uuid: 'co-1', message: { content: [
      { type: 'thinking', thinking: 'THINK_OK' },
      { type: 'text', text: 'CHILD_OK:' + readJson.output },
    ] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'cb-child-ok', is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#,
    )
    .unwrap();

    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("cb-cs-tier-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": { "provider_id": "cb", "model_id": model, "default_thinking": thinking }
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "cb-cs-create",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "enable_prefetch": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 1. Success turn
    f.service
        .turn_send(
            &f.admin,
            command(
                "cb-cs-turn-1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "OK_CHILD"}]}),
            ),
        )
        .await
        .unwrap();
    let fin1 = f.finalized(&sid).await;
    assert!(fin1["text"].as_str().unwrap().contains("PARENT_OK:CHILD_OK:"), "{fin1}");

    let started = f.events(&sid, "subagent.started");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["child_session"], true);
    let ok_child_id = started[0]["child_id"].as_str().unwrap().to_owned();

    // Parent must NOT contain child's read tool.state
    let parent_reads: Vec<_> = f.events(&sid, "tool.state").into_iter().filter(|e| e["name"] == "read").collect();
    assert!(parent_reads.is_empty(), "child read leaked into parent tool.state: {parent_reads:?}");

    // Child stream must contain task, run.started, parts, read tool.state, assistant message.finalized, run.finished
    let child_msgs = f.events(&ok_child_id, "message.finalized");
    assert!(child_msgs.iter().any(|m| m["role"] == "user" && m["text"].as_str().unwrap().contains("OK_TASK_BRIEF")));
    assert!(child_msgs.iter().any(|m| m["role"] == "assistant"
        && m["complete"] == true
        && m["text"].as_str().unwrap().contains("CHILD_OK:")));
    let child_parts = f.events(&ok_child_id, "message.part");
    assert!(child_parts.iter().any(|p| p["kind"] == "reasoning" && p["text"] == "THINK_OK"));
    assert!(child_parts.iter().any(|p| p["kind"] == "text" && p["text"].as_str().unwrap().contains("CHILD_OK:")));
    let child_tools = f.events(&ok_child_id, "tool.state");
    assert!(child_tools.iter().any(|t| t["name"] == "read" && t["state"] == "running"));
    assert!(child_tools.iter().any(|t| t["name"] == "read" && t["state"] == "completed"));
    let child_fin = f.events(&ok_child_id, "run.finished");
    assert_eq!(child_fin.len(), 1);
    assert_eq!(child_fin[0]["status"], "succeeded");

    // 2. Failure turn
    f.service
        .turn_send(
            &f.admin,
            command(
                "cb-cs-turn-2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "FAIL_CHILD"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let started_all = f.events(&sid, "subagent.started");
    assert_eq!(started_all.len(), 2);
    let fail_child_id = started_all[1]["child_id"].as_str().unwrap().to_owned();
    let fail_fin = f.events(&fail_child_id, "run.finished");
    assert_eq!(fail_fin.len(), 1);
    assert_eq!(fail_fin[0]["status"], "failed");
    assert!(!f.events(&fail_child_id, "error.recorded").is_empty());

    // 3. session.list excludes child sessions; session.get & session.subagents expose them
    let list_ids: Vec<String> = f.service.session_list(json!({})).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["session_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(list_ids, vec![sid.clone()]);

    let summary = f.service.session_get(json!({"session_id": sid, "include": "summary"})).unwrap();
    assert_eq!(summary["summary"]["subagent_count"], 2);

    let subs = f.service.session_subagents(json!({"session_id": sid})).unwrap();
    let items = subs["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["child_id"], fail_child_id);
    assert_eq!(items[0]["state"], "failed");
    assert_eq!(items[0]["trigger_reason"], "测试失败子会话");
    assert_eq!(items[1]["child_id"], ok_child_id);
    assert_eq!(items[1]["state"], "completed");
    assert_eq!(items[1]["tier"], "med");
    assert_eq!(items[1]["model"], "claude-med");
    assert_eq!(items[1]["child_session"], true);

    // 4. Non-API child session is strictly read-only
    let err_turn = f
        .service
        .turn_send(
            &f.admin,
            command("deny-child-turn", json!({"session_id": ok_child_id, "content": [{"type": "text", "text": "hi"}]})),
        )
        .await
        .unwrap_err();
    assert!(err_turn.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{err_turn}");
    let err_upd = f
        .service
        .session_update(
            &f.admin,
            command(
                "deny-child-upd",
                json!({"session_id": ok_child_id, "expected_seq": "1", "patch": {"title": "hack"}}),
            ),
        )
        .await
        .unwrap_err();
    assert!(err_upd.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{err_upd}");
    let err_ensure = f.service.ensure_session(&ok_child_id).err().unwrap();
    assert!(err_ensure.to_string().contains("PRIVATE_SUBAGENT_SESSION"), "{err_ensure}");

    // 5. Cascade archive & delete
    f.service
        .session_archive(
            &f.admin,
            command("arch-parent", json!({"session_id": sid, "expected_seq": f.seq(&sid), "archived": true})),
        )
        .await
        .unwrap();
    let child_state: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT state FROM session WHERE id=?1", [&ok_child_id], |r| r.get(0))?))
        .unwrap();
    assert_eq!(child_state, "archived");
    f.service.session_delete(&f.admin, command("del-parent", json!({"session_id": sid}))).await.unwrap();
    let remaining: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM session WHERE id IN (?1,?2,?3)",
                [&sid, &ok_child_id, &fail_child_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(remaining, 0);

    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_image_delivery_and_writable_tools_parity() {
    struct NoVisionProvider;
    impl RequestProvider for NoVisionProvider {
        fn capabilities(&self) -> RequestCapabilities {
            RequestCapabilities { supports_vision: false, ..RequestCapabilities::native_api(200_000) }
        }
        fn prepare(&self, _request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
            Err(ProviderError::Transport { message: "unused".into(), retryable: false })
        }
        fn start(
            &self,
            _wire: WireRequest,
            _cancel: CancellationToken,
        ) -> BoxFuture<std::result::Result<ModelStream, ProviderError>> {
            Box::pin(async { Err(ProviderError::Transport { message: "unused".into(), retryable: false }) })
        }
    }

    let mut feat = HarnessFeatures::default();
    feat.tool_surface_mode = harness_types::ToolSurfaceMode::ClassicTools;
    feat.targeted_verify = true;
    feat.proof_carrying_patch = true;
    let ext = vec![json!({
        "name": "mcp__custom__ping",
        "description": "ping",
        "parameters": {"type": "object", "properties": {}, "additionalProperties": false}
    })];
    let writable = subagent::build_writable_subagent_schema(&feat, &ext);
    let writable_names: Vec<&str> =
        writable["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in [
        "read",
        "write",
        "edit",
        "glob",
        "grep",
        "bash",
        "browser",
        "verify_targets",
        "patch_proof",
        "run_code",
        "mcp__custom__ping",
    ] {
        assert!(writable_names.contains(&expected), "missing {expected} in {writable_names:?}");
    }
    assert!(writable_names.contains(&"report"), "subagents may report: {writable_names:?}");
    for forbidden in ["subagent", "effort", "history"] {
        assert!(!writable_names.contains(&forbidden), "unexpected {forbidden} in {writable_names:?}");
    }
    let api_writable = subagent::api::ChildSettings { readonly: false, max_rollovers: 2, native_claude: false }
        .schema_with_mcp(&feat, &ext);
    let api_names: Vec<&str> =
        api_writable["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(api_names.contains(&"run_code"));
    assert!(api_names.contains(&"mcp__custom__ping"));
    assert!(api_names.contains(&"report"), "API children may report: {api_names:?}");

    let f = Fixture::new();
    let ws = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("clue.txt"), "CLUE_PARITY").unwrap();
    let png_bytes: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00,
        0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D,
        0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    std::fs::write(ws.join("pixel.png"), png_bytes).unwrap();

    let script = f._dir.path().join("claude-vision-parity-mock.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = (x) => console.log(JSON.stringify(x));
readline.createInterface({ input: process.stdin }).on('line', async (line) => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({ type: 'response', id: r.id, ok: true, result: { state: 'Idle', selfcheck: { sdk: { available: true, resume_session_at_supported: true }, cli: { available: false }, preferred_transport: 'sdk', warnings: [] } } });
    return;
  }
  emit({ type: 'response', id: r.id, ok: true, result: { accepted: true } });
  if (r.op !== 'send_turn') return;
  const env = Object.values(p.mcp_servers)[0].env;
  const prompt = String(p.prompt ?? '');
  if (p.model === 'claude-low') {
    const mode = prompt.includes('NO_VISION') ? 'novision' : 'vision';
    const args = mode === 'vision'
      ? { background: false, brief: 'CHILD_VISION_PNG', context: 'fresh', allow_write: true }
      : { background: false, brief: 'CHILD_NOVISION_PNG', context: 'fresh', model: 'cb_novision/custom-novision', allow_write: false };
    const res = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN },
      body: JSON.stringify({ call_id: 'call-' + mode, tool: 'subagent', arguments: args }),
    });
    const out = await res.json();
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'p-' + mode, uuid: 'p-' + mode, message: { content: [{ type: 'text', text: out.output }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'p-' + mode, is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  } else {
    const headers = { 'Content-Type': 'application/json', 'X-Harness-Mcp-Token': env.HARNESS_MCP_TOKEN };
    if (env.HARNESS_MCP_CATALOG) headers['X-Harness-Mcp-Catalog'] = env.HARNESS_MCP_CATALOG;
    const pngRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
      method: 'POST',
      headers,
      body: JSON.stringify({ call_id: 'img-read', tool: 'read', arguments: { path: 'pixel.png' } }),
    });
    const pngJson = await pngRes.json();
    const content = Array.isArray(pngJson.content) ? pngJson.content : [];
    const hasImage = content.some((b) => b.type === 'image' && b.mimeType === 'image/png' && typeof b.data === 'string' && b.data.length > 0);
    const hasPlaceholder = content.some((b) => b.type === 'text' && String(b.text).includes('模型不可见'));
    let runCodeText = 'SKIP';
    if (prompt.includes('CHILD_VISION_PNG')) {
      const rcRes = await fetch(env.HARNESS_MCP_ENDPOINT, {
        method: 'POST',
        headers,
        body: JSON.stringify({ call_id: 'rc-1', tool: 'run_code', arguments: { code: "return await h.read('clue.txt')" } }),
      });
      const rcJson = await rcRes.json();
      runCodeText = rcJson.ok ? rcJson.output : ('RC_ERR:' + rcJson.output);
    }
    emit({ type: 'event', event: 'stream_message', data: { type: 'assistant', session_id: 'c-' + p.model, uuid: 'c-1', message: { content: [{ type: 'text', text: JSON.stringify({ hasImage, hasPlaceholder, runCodeText }) }] } } });
    emit({ type: 'event', event: 'turn_completed', data: { session_id: 'c-' + p.model, is_error: false } });
    emit({ type: 'event', event: 'state_changed', data: { to: 'Idle' } });
  }
});
"#).unwrap();

    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "cb".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb".into(),
        models: vec!["claude-low".into(), "claude-med".into()],
        has_key: true,
        provider: None,
    });
    f.service.registry.register(ProviderEntry {
        id: "cb_novision".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://cb_nv".into(),
        models: vec!["custom-novision".into()],
        has_key: true,
        provider: Some(Arc::new(NoVisionProvider)),
    });
    for (tier_s, model, thinking) in
        [("low", "claude-low", ThinkingLevel::Off), ("med", "claude-med", ThinkingLevel::Medium)]
    {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("vis-tier-{tier_s}"),
                    json!({
                        "scope": "machine",
                        "tier": tier_s,
                        "primary": { "provider_id": "cb", "model_id": model, "default_thinking": thinking }
                    }),
                ),
            )
            .await
            .unwrap();
    }
    let sid = f
        .service
        .session_create(
            &f.admin,
            command(
                "vis-create",
                json!({
                    "workspace_id": "isolated",
                    "baseline_tier": "low",
                    "policy_id": "auto_approve",
                    "features_override": {"enable_rationale": false, "enable_prefetch": false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Verify ToolGateway parent attachment fallback reads parent attachment cleanly
    let att_blob = f.service.store.put_blob(png_bytes, "image/png").unwrap();
    let sid_att = sid.clone();
    let png_len = png_bytes.len() as i64;
    f.service.store.write_with(move |tx, _| {
        tx.execute(
            "INSERT INTO attachment(id,session_id,blob_hash,name,media_type,bytes,created_at_ms,claimed) VALUES(?1,?2,?3,?4,?5,?6,?7,1)",
            ("att_parent_1", &sid_att, &att_blob.blake3, "parent_pic.png", "image/png", png_len, 1i64),
        )?;
        Ok(())
    }).unwrap();
    let att_path = f.service.store.attachment(&sid, "att_parent_1").unwrap().unwrap().path(&f.service.store);
    std::fs::create_dir_all(att_path.parent().unwrap()).unwrap();
    std::fs::write(&att_path, png_bytes).unwrap();
    let mut child_gw = ToolGateway::new(ws.clone(), f.service.store.clone(), feat.clone());
    child_gw.attach_session(WorkspaceId::new("isolated"), SessionId::new("child-att-test"));
    child_gw.set_fallback_attachment_session(sid.clone());
    let (_, imgs) = child_gw.call_tool_with_images("read", json!({"path": att_path.to_string_lossy()}), None).unwrap();
    assert_eq!(imgs.len(), 1);

    // 1. Vision-capable writable child
    f.service
        .turn_send(
            &f.admin,
            command(
                "vis-t1",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "VISION"}]}),
            ),
        )
        .await
        .unwrap();
    let fin1 = f.finalized(&sid).await;
    let fin1_body = fin1["text"]
        .as_str()
        .unwrap()
        .rsplit_once("\n\n[subagent_dispatch: ")
        .expect("dispatch metadata separates the child answer")
        .0;
    let v1: Value = serde_json::from_str(fin1_body).unwrap();
    assert_eq!(v1["hasImage"], true, "{v1}");
    assert_eq!(v1["hasPlaceholder"], false, "{v1}");
    assert!(v1["runCodeText"].as_str().unwrap().contains("CLUE_PARITY"), "{v1}");

    let vision_child_id = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    assert!(
        f.events(&sid, "tool.state").into_iter().all(|t| t["name"] != "read"),
        "parent should not get child image tool.state"
    );
    assert!(f
        .events(&vision_child_id, "tool.state")
        .into_iter()
        .any(|t| t["name"] == "read" && t["images"].as_array().is_some_and(|a| a.len() == 1)));

    // 2. Non-vision child degrades gracefully without image block
    f.service
        .turn_send(
            &f.admin,
            command(
                "vis-t2",
                json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "NO_VISION"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let msgs = f.events(&sid, "message.finalized");
    let fin2 = msgs.into_iter().rfind(|m| m["role"] == "assistant" && m["complete"] == true).unwrap();
    let fin2_body = fin2["text"]
        .as_str()
        .unwrap()
        .rsplit_once("\n\n[subagent_dispatch: ")
        .expect("dispatch metadata separates the child answer")
        .0;
    let v2: Value = serde_json::from_str(fin2_body).unwrap();
    assert_eq!(v2["hasImage"], false, "{v2}");
    assert_eq!(v2["hasPlaceholder"], true, "{v2}");

    bridge.shutdown(Duration::from_secs(2)).await;
}
