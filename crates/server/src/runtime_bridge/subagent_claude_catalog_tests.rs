use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_child_catalog_changes_only_at_a_surface_or_permission_boundary() {
    let f = Fixture::new();
    let workspace = f._dir.path().join("data/workspaces/isolated");
    std::fs::create_dir_all(&workspace).unwrap();
    let script = f._dir.path().join("claude-catalog-mock.mjs");
    std::fs::write(
        &script,
        r#"
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import readline from 'node:readline';

const emit = frame => console.log(JSON.stringify(frame));
let live = null;
let seq = 0;
readline.createInterface({ input: process.stdin }).on('line', async line => {
  const request = JSON.parse(line), p = request.params ?? {};
  if (request.op === 'initialize') {
    live = p.session_id ?? null;
    emit({ type:'response', id:request.id, ok:true, result:{ state:'Idle', selfcheck:{
      sdk:{available:true,resume_session_at_supported:true}, cli:{available:false},
      preferred_transport:'sdk', warnings:[] } } });
    return;
  }
  emit({ type:'response', id:request.id, ok:true, result:{accepted:true} });
  if (request.op !== 'send_turn') return;

  const bridge = p.mcp_servers.harness;
  const env = bridge.env;
  const endpoint = env.HARNESS_MCP_ENDPOINT;
  assert.equal(new URL(endpoint).hostname, '127.0.0.1');
  const window = p.context_handoff;
  // Match the real SDK windowClient: its overlaid directory is sent to the shim.
  const catalog = window?.catalog_id ?? env.HARNESS_MCP_CATALOG;
  assert.ok(catalog);
  const headers = { 'content-type':'application/json', 'x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
    'x-harness-mcp-catalog':catalog };
  const call = (tool, args) => fetch(endpoint, {
    method:'POST', headers, body:JSON.stringify({tool,arguments:args}),
  });
  const discover = () => {
    const proc = spawnSync(bridge.command, bridge.args, {
      env:{...process.env,...env,HARNESS_MCP_CATALOG:catalog}, encoding:'utf8',
      input:JSON.stringify({jsonrpc:'2.0',id:1,method:'tools/list'})+'\n',
    });
    assert.equal(proc.status, 0, proc.stderr);
    const tools = JSON.parse(proc.stdout.trim()).result?.tools;
    assert.ok(Array.isArray(tools), proc.stdout);
    return tools;
  };
  const write = (tag, data) =>
    fs.writeFileSync(new URL('./catalog-' + tag + '.json', import.meta.url), JSON.stringify(data));
  const control = async (op, args) => {
    const endpoint = new URL(window.endpoint);
    assert.equal(endpoint.hostname, '127.0.0.1');
    const response = await fetch(endpoint, {method:'POST',
      headers:{...headers, 'x-harness-window-nonce':window.nonce,
        'x-harness-mcp-catalog':window.catalog_id},
      body:JSON.stringify({op,...args}),
    });
    const data = await response.json();
    assert.ok(response.ok, JSON.stringify(data));
    return data;
  };

  const prompt = String(p.prompt ?? '');
  const child = prompt.match(/CATALOG_CHILD_(FORK_INITIAL|FORK_FIRST|FORK_SECOND|FRESH_INITIAL|FRESH_FIRST|FORCE_READONLY)/)?.[1];
  const resume = /^RESUME:([^:]+):([A-Z_]+)$/.exec(prompt);
  const restored = p.session_id ?? live;
  const native = restored ?? (child?.startsWith('FORK') ? 'fixture-fork'
    : child ? 'fixture-fresh' : 'fixture-parent');
  if (window) {
    await control('enabled');
    await control('observe', {native,tokens:1024,request:'catalog-' + ++seq});
  }

  let text;
  if (child) {
    const tools = discover();
    // The inherited directory is only advertisement: it does not let a child nest.
    const nesting = await call('subagent', {brief:'unauthorized fixture',background:false});
    const blockedWrite = child === 'FORCE_READONLY'
      ? (await call('write', {path:'must-not-exist.txt',content:'fixture'})).status : null;
    write(child, {catalog,tools,restored,native,nesting:nesting.status,blockedWrite});
    text = 'CATALOG_OK_' + child;
  } else {
    const tag = resume?.[2] ?? (prompt === 'NEW_FORK' ? 'FORK_INITIAL' : 'FRESH_INITIAL');
    assert.ok(resume || prompt === 'NEW_FORK' || prompt === 'NEW_FRESH', prompt);
    if (tag === 'FORK_INITIAL') write('PARENT', {catalog,tools:discover()});
    const args = {brief:'CATALOG_CHILD_' + tag,background:false,
      ...(resume ? {resume:resume[1]} : {context:prompt === 'NEW_FORK' ? 'fork' : 'fresh'}),
      ...(tag === 'FORCE_READONLY' ? {allow_write:false} : {}),
    };
    const response = await call('subagent', args);
    const result = await response.json();
    assert.ok(response.ok && result.ok, JSON.stringify(result));
    text = result.output;
  }
  if (window) await control('complete', {normal:true});
  live = native;
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,
    uuid:'catalog-' + seq, message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#,
    )
    .unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        claude_config_dir: Some(f._dir.path().join("fixture-claude-home")),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "catalog-fixture".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["claude-low".into()],
        has_key: true,
        provider: None,
    });
    for tier in ["low", "med"] {
        f.service
            .tier_set(
                &f.admin,
                command(
                    &format!("catalog-tier-{tier}"),
                    json!({
                        "scope":"machine", "tier":tier, "primary":{
                            "provider_id":"catalog-fixture","model_id":"claude-low","default_thinking":"off"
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
                "catalog-session",
                json!({
                    "workspace_id":"isolated","baseline_tier":"low","policy_id":"auto_approve",
                    "features_override":{
                        "tool_surface_mode":"compact_2","enable_prefetch":false,"enable_rationale":false,
                        "enable_skeletal_handoff":true,"enable_claude_in_turn_handoff":true
                    }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    async fn dispatch(f: &Fixture, sid: &str, n: usize, prompt: String, tag: &str) -> Value {
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("catalog-turn-{n}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":prompt}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), async {
            while f.events(sid, "run.finished").len() < n {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fixture parent turn must finish");
        let messages = f.events(sid, "message.finalized");
        let last = messages
            .iter()
            .rfind(|m| m["role"] == "assistant" && m["complete"] == true)
            .expect("fixture parent must relay the child's result");
        let marker = format!("CATALOG_OK_{tag}");
        assert!(last["text"].as_str().unwrap().contains(&marker), "{last}");
        read(f, tag)
    }

    fn read(f: &Fixture, tag: &str) -> Value {
        serde_json::from_slice(
            &std::fs::read(f._dir.path().join(format!("catalog-{tag}.json"))).unwrap(),
        )
        .unwrap()
    }
    let named = |snapshot: &Value, tool: &str| {
        snapshot["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == tool)
    };
    let child_id = |n: usize| {
        f.events(&sid, "subagent.started")[n]["child_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let fork = dispatch(&f, &sid, 1, "NEW_FORK".into(), "FORK_INITIAL").await;
    let parent = read(&f, "PARENT");
    let fork_id = child_id(0);
    assert_eq!(fork["restored"], Value::Null);
    assert_eq!(fork["catalog"], parent["catalog"]);
    assert_eq!(
        fork["tools"], parent["tools"],
        "explicit fork keeps parent bytes"
    );
    assert!(named(&fork, "subagent"));
    assert_eq!(
        fork["nesting"], 400,
        "advertisement does not permit nesting"
    );

    let first = dispatch(
        &f,
        &sid,
        2,
        format!("RESUME:{fork_id}:FORK_FIRST"),
        "FORK_FIRST",
    )
    .await;
    let second = dispatch(
        &f,
        &sid,
        3,
        format!("RESUME:{fork_id}:FORK_SECOND"),
        "FORK_SECOND",
    )
    .await;
    for snapshot in [&first, &second] {
        assert_eq!(snapshot["restored"], fork["native"]);
        assert!(!named(snapshot, "subagent"));
        assert!(named(snapshot, "read") && named(snapshot, "write"));
        assert_eq!(snapshot["nesting"], 400);
    }
    assert_ne!(first["catalog"], fork["catalog"]);
    assert_ne!(
        first["tools"], fork["tools"],
        "fork adoption and child-local pinning are different surfaces"
    );
    assert_eq!(first["catalog"], second["catalog"]);
    assert_eq!(
        first["tools"], second["tools"],
        "equal child policy yields byte-stable definitions and order"
    );
    assert!(f.events(&fork_id, "context.bridge_handoff").is_empty());

    let fresh = dispatch(&f, &sid, 4, "NEW_FRESH".into(), "FRESH_INITIAL").await;
    let fresh_id = child_id(3);
    let fresh_resume = dispatch(
        &f,
        &sid,
        5,
        format!("RESUME:{fresh_id}:FRESH_FIRST"),
        "FRESH_FIRST",
    )
    .await;
    assert_eq!(fresh_resume["restored"], fresh["native"]);
    assert_eq!(fresh_resume["catalog"], fresh["catalog"]);
    assert_eq!(
        fresh_resume["tools"], fresh["tools"],
        "no drift at unchanged child policy"
    );
    assert_eq!(first["tools"], fresh["tools"]);

    let readonly = dispatch(
        &f,
        &sid,
        6,
        format!("RESUME:{fresh_id}:FORCE_READONLY"),
        "FORCE_READONLY",
    )
    .await;
    assert_eq!(readonly["restored"], fresh["native"]);
    assert_ne!(
        readonly["catalog"], fresh["catalog"],
        "a new policy must be reflected"
    );
    assert!(!named(&readonly, "write") && !named(&readonly, "bash"));
    assert_eq!(readonly["blockedWrite"], 400);
    assert!(!workspace.join("must-not-exist.txt").exists());
    assert!(f.events(&fresh_id, "context.bridge_handoff").is_empty());

    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}
