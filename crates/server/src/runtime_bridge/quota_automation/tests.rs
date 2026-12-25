use super::*;
use crate::runtime_bridge::test_support::{command, until, Fixture};

mod handoffs;
mod keepers;
mod notices;
mod rejections;
mod teams;

pub(super) const PROVIDER: &str = "claude-fixture";
pub(super) const MODEL: &str = "claude-haiku-5-5";

pub(super) async fn fixture() -> (Fixture, String, String, i64, i64) {
    fixture_from(Fixture::new()).await
}

async fn fixture_from(f: Fixture) -> (Fixture, String, String, i64, i64) {
    let first_reset = auth::now_ms() + 240_000;
    let next_reset = first_reset + 18_000_000;
    let path = f._dir.path().join("quota-automation-bridge.mjs");
    std::fs::write(
        &path,
        MOCK.replace("FIRST_RESET", &first_reset.to_string()).replace("NEXT_RESET", &next_reset.to_string()),
    )
    .unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(path),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge);
    f.service.registry.register(ProviderEntry {
        id: PROVIDER.into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec![MODEL.into()],
        has_key: true,
        provider: None,
    });
    let session = |id| {
        f.service
            .session_create(
                &f.admin,
                command(
                    id,
                    json!({
                        "workspace_id":"isolated", "explicit_model":format!("{PROVIDER}/{MODEL}"), "thinking":"low",
                        "features_override":{"enable_prefetch":false,"enable_turn_quota":false}
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let sid = session("create-active");
    let inactive = session("create-inactive");
    (f, sid, inactive, first_reset, next_reset)
}

const MOCK: &str = r#"
import fs from 'node:fs';
import readline from 'node:readline';
const emit = value => console.log(JSON.stringify(value));
const file = name => new URL('./' + name, import.meta.url);
let n = 0, rejectResume = false, child;
const observed = (id, used, reset) => ({ id, used_percent:used, reset_at_ms:reset, observed_at_ms:Date.now(), source:'claude:usage' });
const meter = (used, reset) => emit({type:'event',event:'quota',data:{stale:false,observed_at_ms:Date.now(),windows:[
  observed('five_hour',used,reset), observed('seven_day',used, NEXT_RESET + 604800000),
]}});
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  const send = result => emit({type:'response',id:r.id,ok:true,result});
  if (r.op === 'initialize') return send({state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}});
  if (r.op === 'steer') {
    const refused = fs.existsSync(file('refuse-steer'));
    fs.appendFileSync(file('steers.jsonl'), JSON.stringify({content:p.content,refused}) + '\n');
    if (refused) return emit({type:'response',id:r.id,ok:false,error:{code:'HANDOFF_IN_PROGRESS',message:'Context window is switching'}});
    send({queued:true});
    const { env } = child.mcp_servers.harness;
    const response = await fetch(env.HARNESS_MCP_ENDPOINT, {method:'POST',headers:{'content-type':'application/json',
      'x-harness-mcp-token':env.HARNESS_MCP_TOKEN,'x-harness-mcp-catalog':child.context_handoff?.catalog_id ?? env.HARNESS_MCP_CATALOG},
      body:JSON.stringify({tool:'read',arguments:{path:'missing.txt',rationale:'use a tool after the notice'}})});
    return fs.writeFileSync(file('tool-result.json'), await response.text());
  }
  send({accepted:true});
  if (r.op !== 'send_turn') return;
  const prompt = p.prompt ?? '';
  if (prompt.includes('child-works')) {
    child = p;
    fs.writeFileSync(file('child-running'), '');
    while (!fs.existsSync(file('finish-child'))) await new Promise(done => setTimeout(done, 10));
  }
  if (prompt === 'below') meter(89.9, FIRST_RESET);
  if (prompt === 'cross') meter(90, FIRST_RESET);
  if (prompt === 'keeper-weekly-only') emit({type:'event',event:'quota',data:{stale:false,observed_at_ms:Date.now(),windows:[observed('seven_day',99,NEXT_RESET)]}});
  if (prompt === 'next-high') meter(97, NEXT_RESET);
  if (prompt === 'arm-resume-rejection') rejectResume = true;
  const retry = rejectResume && prompt.includes('The quota is back. Read the ledger');
  if (retry) rejectResume = false;
  const rejected = prompt === 'reject' || retry;
  if (!rejected) emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'quota-fixture',uuid:'reply-'+(++n),message:{content:[{type:'text',text:prompt.includes('The quota is back. Read the ledger')?'mock-resumed':'ok'}]}}});
  emit({type:'event',event:'turn_completed',data:{session_id:'quota-fixture',is_error:rejected,result_text:rejected?'HTTP 429 '+ JSON.stringify({error:{reset_at_ms:retry ? NEXT_RESET : FIRST_RESET}}):undefined}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#;

pub(super) async fn send(f: &Fixture, runtime: &RuntimeService, sid: &str, id: &str) {
    runtime
        .turn_send(
            &f.admin,
            command(
                id,
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]
                }),
            ),
        )
        .await
        .unwrap();
}

pub(super) async fn finished(f: &Fixture, sid: &str, count: usize) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let events = f.events(sid, "run.finished");
            if events.len() >= count {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} finished turns; got {:?}", f.events(sid, "run.finished")))
}

async fn turn_ultra_off(f: &Fixture, sid: &str) {
    // The last events of the turn before may still arrive: on a version conflict, try again with the new number.
    tokio::time::timeout(Duration::from_secs(30), async {
        for attempt in 0.. {
            let params = command(
                &format!("ultra-off-{attempt}"),
                json!({"session_id":sid,"expected_seq":f.seq(sid),"patch":{"ultra":false}}),
            );
            match f.service.session_update(&f.admin, params).await {
                Ok(_) => break,
                Err(error) if error.code == -32005 => tokio::time::sleep(Duration::from_millis(10)).await,
                Err(error) => panic!("turning Ultra off failed: {error:?}"),
            }
        }
    })
    .await
    .expect("session kept changing while turning Ultra off");
}

/// Ticks while another connection holds the write lock of the database, so a tick that writes fails.
/// While a quota is high there is a tick every few seconds, and every write keeps the sessions waiting.
pub(super) fn tick_without_writing(f: &Fixture, now: i64) {
    let other = rusqlite::Connection::open(f._dir.path().join("data/database.sqlite")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    f.service.quota_tick(now).expect("a tick without news must not write");
}

pub(super) fn wait_reset(store: &Store, sid: &str) -> Option<i64> {
    store
        .read_with(|c| {
            let mut q = c.prepare("SELECT reset_at_ms FROM quota_wait WHERE session_id=?1")?;
            let mut rows = q.query([sid])?;
            Ok(if let Some(row) = rows.next()? { Some(row.get(0)?) } else { None })
        })
        .unwrap()
}

/// What the stream says about telling a running child to wrap up.
pub(super) fn child_notices(f: &Fixture, sid: &str) -> Vec<Value> {
    f.events(sid, "provider.warning").into_iter().filter(|e| e["code"] == "QUOTA_CHILD_NOTICE").collect()
}

pub(super) fn notices(f: &Fixture, sid: &str, kind: &str) -> Vec<Value> {
    f.events(sid, "input.enqueued").into_iter().filter(|e| e["notification"]["kind"] == kind).collect()
}

#[harness_fixture_test::test]
async fn settings_are_enabled_by_default_and_patch_persisted() {
    let f = Fixture::new();
    let defaults = json!({"config":{"enabled":true,"threshold_percent":90,"credits_fallback":false}});
    assert_eq!(f.service.quota_automation_get().unwrap(), defaults);
    assert!(f.service.quota_automation_set(&f.admin, json!({"config":{"threshold_percent":0}})).is_err());
    f.service.quota_automation_set(&f.admin, json!({"config":{"enabled":false}})).unwrap();
    f.service.quota_automation_set(&f.admin, json!({"config":{"threshold_percent":93}})).unwrap();
    f.service.quota_automation_set(&f.admin, json!({"config":{"credits_fallback":true}})).unwrap();
    assert_eq!(
        f.restart().quota_automation_get().unwrap(),
        json!({"config":{"enabled":false,"threshold_percent":93,"credits_fallback":true}})
    );
    f.shutdown().await;
}

pub(super) fn fixture_lead(f: &Fixture, root: &str, id: &str, native_claude: bool) {
    use harness_store::{
        job_notifications::BackgroundSubagentJob,
        team::{TeamCardSpec, TeamKind},
    };
    let (root, id) = (root.to_owned(), id.to_owned());
    f.service.store.write_with(move |tx,_| {
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES (?1,'session',0)", [&id])?;
        tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,
            policy_json,settings_json,state,created_at_ms,updated_at_ms,active_tier,baseline_tier)
            SELECT ?1,workspace_id,id,?1,backend_id,model_id,features_json,policy_json,
            json_set(settings_json,'$.api_child',json_object('readonly',json('true'),'native_claude',json(?3),'max_rollovers',0)),
            'idle',0,0,active_tier,baseline_tier FROM session WHERE id=?2",
            (&id,&root,if native_claude { "true" } else { "false" }))?;
        BackgroundSubagentJob {id:format!("job-{id}"),parent:root,child:id,origin_run:"fixture-board".into(),
            call:"fixture-lead".into(),team:Some(TeamCardSpec {task:"Read offline fixture".into(),needs:None,acceptance:None})}
            .insert_with_kind(tx, 1, TeamKind::Lead)?;
        Ok(())
    }).unwrap();
}

fn pause_target(provider: &str, model: &str, thinking: ThinkingLevel) -> harness_runtime::ResolvedModelTarget {
    harness_runtime::ResolvedModelTarget {
        provider_id: provider.into(),
        model_id: model.into(),
        thinking,
        tier: Tier::Low,
        alias: None,
    }
}
