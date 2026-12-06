//! Synthetic API transport. No SDK, network, credentials or paid calls.
use super::*;

fn seed_card(f: &Fixture, root: &str) {
    let root = root.to_owned();
    f.service.store.write_with(move |tx, _| {
        tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",[&root])?;
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('author','session',0)",[])?;
        tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
          SELECT 'author',workspace_id,id,'fixture','fixture','fixture','{}','{}','{}','idle',0,0 FROM session WHERE id=?1",[&root])?;
        harness_store::job_notifications::BackgroundSubagentJob {
            id:"author-job".into(), parent:root, child:"author".into(), call:"dispatch".into(), origin_run:"board".into(),
            team:Some(harness_store::team::TeamCardSpec { task:"Review synthetic interface".into(), needs:None, acceptance:None }),
        }.insert(tx,1)?;
        Ok(())
    }).unwrap();
}

fn ask(f: &Fixture, root: &str, text: &str) {
    let root = root.to_owned();
    let text=text.to_owned();
    f.service.store.write_with(move |tx, _| harness_store::team::ask(tx, "author", "author", &root, &text)).unwrap();
}

fn team_note_count(request: &PreparedRequest, text: &str) -> usize {
    request.messages.iter().flat_map(|m| &m.blocks)
        .filter(|b| matches!(b,Block::HarnessNote{source,text:body} if source=="team" && body.contains(text))).count()
}

async fn send(f:&Fixture, sid:&str, id:&str) {
    f.service.turn_send(&f.admin, command(id, json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"Synthetic task"}]}))).await.unwrap();
}

async fn wait_for_requests(provider:&RecordingSubagentProvider, count:usize) {
    tokio::time::timeout(Duration::from_secs(10),async {
        while provider.requests.lock().unwrap().len()<count { tokio::time::sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_api_sends_directed_tail_after_tool_result_and_keeps_prefix() {
    let (f,p,sid)=setup_tiered_fixture("auto_approve").await;
    seed_card(&f,&sid);
    let gate=Arc::new(tokio::sync::Notify::new());
    p.low_scripts.lock().unwrap().push_back(ScriptAction::Wait(gate.clone(),
        tool_call_events("read-a","glob",json!({"pattern":"*.rs"}))));
    p.push_low(tool_call_events("read-b","glob",json!({"pattern":"*.ts"})));
    p.push_low(vec![ModelEvent::TextDelta{text:"complete".into()}]);
    send(&f,&sid,"turn1").await;
    wait_for_requests(&p,1).await;
    ask(&f,&sid,"SYNTHETIC_INTERFACE");
    gate.notify_one();
    f.finalized(&sid).await;
    let req=p.take_requests(); assert_eq!(req.len(),3);
    assert_eq!(team_note_count(&req[0],"SYNTHETIC_INTERFACE"),0);
    assert_eq!(team_note_count(&req[1],"SYNTHETIC_INTERFACE"),1);
    assert_eq!(req[1].messages.last().unwrap().blocks.len(),1);
    assert!(matches!(&req[1].messages.last().unwrap().blocks[0], Block::HarnessNote{source,..} if source=="team"));
    assert!(req[1].messages[..req[1].messages.len()-1].iter().flat_map(|m| &m.blocks)
        .any(|b| matches!(b,Block::ToolResult{call_id,..} if call_id.as_str()=="read-a")));
    assert_eq!(team_note_count(&req[2],"SYNTHETIC_INTERFACE"),1);
    // The third request keeps the original message; it does not append a new delivery.
    assert!(req[2].messages.starts_with(&req[1].messages));
    assert_eq!(req[0].tools_schema,req[1].tools_schema);
    assert_eq!(req[0].system_layers,req[1].system_layers);
    assert!(f.service.store.read_with(|db| harness_store::team::offer(db,&sid)).unwrap().is_none());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_api_first_request_after_skeletal_rollover_uses_durable_offer() {
    let (f,p,sid)=setup_tiered_fixture("auto_approve").await;
    seed_card(&f,&sid);
    p.push_low(vec![ModelEvent::TextDelta{text:"initial".into()}]);
    send(&f,&sid,"first").await; f.finalized(&sid).await;
    let first=p.take_requests().pop().unwrap();
    for i in 1..=9 { ask(&f,&sid,&format!("AFTER_WINDOW_{i}")); }
    f.service.session_context_mutate(&f.admin,"session.compact",command("switch",
        json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"}))).await.unwrap();
    p.push_low(vec![ModelEvent::TextDelta{text:"continued".into()}]);
    send(&f,&sid,"second").await;
    wait_for_requests(&p,1).await; f.finalized(&sid).await;
    let second=p.take_requests().pop().unwrap();
    assert_eq!(team_note_count(&first,"AFTER_WINDOW"),0);
    assert_eq!(team_note_count(&second,"AFTER_WINDOW"),1);
    assert_eq!(team_note_count(&second,"AFTER_WINDOW_9"),1);
    assert!(matches!(&second.messages.last().unwrap().blocks[0], Block::HarnessNote{source,..} if source=="team"));
    assert!(f.service.store.read_with(|db| harness_store::team::offer(db,&sid)).unwrap().is_none());
    // The same first packet with no pending delivery is byte-identical.
    let mut untouched=second.clone();
    untouched.messages.pop();
    let before=serde_json::to_vec(&untouched).unwrap();
    assert!(super::super::provider_backend::append_team_offer(&mut untouched,None).is_none());
    assert_eq!(serde_json::to_vec(&untouched).unwrap(),before);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_api_failed_transport_does_not_commit_delivery_cursor() {
    let (f,p,sid)=setup_tiered_fixture("auto_approve").await; seed_card(&f,&sid);
    ask(&f,&sid,"NOT_SENT");
    p.low_scripts.lock().unwrap().push_back(ScriptAction::Error(ProviderError::Protocol{message:"synthetic send rejected".into()}));
    send(&f,&sid,"failure").await;
    tokio::time::timeout(Duration::from_secs(10),async {
        while f.events(&sid,"run.finished").is_empty() { tokio::time::sleep(Duration::from_millis(5)).await; }
    }).await.unwrap();
    assert_eq!(team_note_count(&p.take_requests()[0],"NOT_SENT"),1);
    assert!(f.service.store.read_with(|db| harness_store::team::offer(db,&sid)).unwrap().is_some());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_api_cursor_write_error_keeps_the_already_sent_response() {
    let (f,p,sid)=setup_tiered_fixture("auto_approve").await; seed_card(&f,&sid);
    ask(&f,&sid,"SENT_BEFORE_WRITE");
    f.service.store.write_with(|tx,_| {
        tx.execute_batch("CREATE TRIGGER reject_cursor BEFORE INSERT ON team_owner_cursor
            BEGIN SELECT RAISE(ABORT,'synthetic cursor write failure'); END;")?;
        Ok(())
    }).unwrap();
    p.push_low(vec![ModelEvent::TextDelta{text:"still visible".into()}]);
    send(&f,&sid,"open").await;
    assert_eq!(f.finalized(&sid).await["text"],"still visible");
    assert_eq!(team_note_count(&p.take_requests()[0],"SENT_BEFORE_WRITE"),1);
    assert!(f.service.store.read_with(|db| harness_store::team::offer(db,&sid)).unwrap().is_some());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_api_admitted_fresh_child_can_publish_on_its_card_without_rerouting() {
    let (f,p,sid)=setup_tiered_fixture("auto_approve").await;
    seed_card(&f,&sid); // A board already exists; this is not API-first board creation.
    p.push_low(tool_call_events("dispatch-api","subagent",json!({"task":"Check interface",
        "context":"fresh","tier":"med","background":true,"team_card":{}})));
    p.push_low(vec![ModelEvent::TextDelta{text:"parent continues".into()}]);
    p.push_med(tool_call_events("publish","team",json!({"action":"post_fact","text":"API_CHILD_FACT"})));
    p.push_med(vec![ModelEvent::TextDelta{text:"member report".into()}]);
    send(&f,&sid,"native-team").await;
    tokio::time::timeout(Duration::from_secs(10),async {
        loop {
            let published=f.service.store.read_with(|db| Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM team_fact WHERE body='API_CHILD_FACT')",[],|r|r.get::<_,bool>(0)
            )?)).unwrap();
            if published {break}
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let reqs=p.take_requests();
    let child=reqs.iter().find(|r|r.tier==Tier::Med).expect("native member request");
    assert_eq!(child.provider_id.as_str(),"tiered");
    let team=child.tools_schema["tools"].as_array().unwrap().iter().find(|v|v["name"]=="team").unwrap();
    assert!(team["parameters"]["properties"]["action"]["enum"].as_array().unwrap()
        .iter().any(|v|v=="post_fact"));
}

pub(super) async fn wait_for_ultra_card(f: &Fixture, owner: &str, kind: &str) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let found = f.service.store.read_with(|db| {
                let mut stmt=db.prepare(
                    "SELECT c.child FROM team_card c JOIN team_cards v ON c.child=v.child WHERE v.owner=?1 AND c.kind=?2"
                )?;
                let mut rows=stmt.query((owner,kind))?;
                Ok(rows.next()?.map(|r| r.get::<_,String>(0)).transpose()?)
            }).unwrap();
            if let Some(child) = found { break child }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap_or_else(|_| panic!(
        "Ultra admission timed out waiting for {kind}; owner: {} started / {} finished, errors: {:?}",
        f.events(owner, "run.started").len(), f.events(owner, "run.finished").len(),
        f.events(owner, "error.recorded"),
    ))
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_native_lead_can_dispatch_one_layer_but_member_cannot() {
    let (f,p,sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",[&root])?;
        Ok(())
    }).unwrap();
    p.push_low(tool_call_events("dispatch-lead","subagent",json!({
        "task":"Lead synthetic interface", "kind":"lead", "context":"fresh", "team_card":{}
    })));
    p.push_low(vec![ModelEvent::TextDelta{text:"main delegated".into()}]);
    p.push_med(tool_call_events("dispatch-member","subagent",json!({
        "task":"Member checks synthetic interface", "kind":"one_shot", "context":"fresh", "tier":"high", "team_card":{}
    })));
    p.push_med(vec![ModelEvent::TextDelta{text:"lead delegated".into()}]);
    p.push_high(tool_call_events("disallowed-member-dispatch","subagent",json!({
        "task":"This may not create another child", "kind":"one_shot", "context":"fresh", "team_card":{}
    })));
    p.push_high(vec![ModelEvent::TextDelta{text:"member completed".into()}]);
    send(&f,&sid,"native-ultra-lead").await;
    let lead = wait_for_ultra_card(&f,&sid,"lead").await;
    let member = wait_for_ultra_card(&f,&lead,"one_shot").await;
    tokio::time::timeout(Duration::from_secs(10),async {
        loop {
            if p.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str()==member).count() >= 2 { break; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("member receives blocked call result");
    let req = p.take_requests();
    let first = |id:&str| req.iter().find(|r| r.session_id.as_str()==id).unwrap();
    let dispatch = |r:&PreparedRequest| r.tools_schema["tools"].as_array().unwrap().iter().find(|t| t["name"]=="subagent").cloned();
    assert_eq!(dispatch(first(&sid)).unwrap()["parameters"]["properties"]["kind"]["enum"], json!(["lead","one_shot","review"]));
    assert_eq!(first(&lead).tier,Tier::Med);
    assert_eq!(dispatch(first(&lead)).unwrap()["parameters"]["properties"]["kind"]["enum"], json!(["one_shot","resident"]));
    assert_eq!(first(&member).tier,Tier::High);
    assert!(dispatch(first(&member)).is_none());
    let after_call = req.iter().filter(|r| r.session_id.as_str()==member).nth(1).unwrap();
    assert!(after_call.messages.iter().flat_map(|m| &m.blocks).any(|b|
        matches!(b, Block::ToolResult{call_id,is_error:true,..} if call_id.as_str()=="disallowed-member-dispatch")));
    assert_eq!(f.service.store.read_with(|db| Ok(db.query_row(
        "SELECT count(*) FROM session WHERE parent_session_id=?1", [&member], |r| r.get::<_, i64>(0)
    )?)).unwrap(),0);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_stop_lead_after_its_first_turn_stops_its_running_member() {
    let (f,p,sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",[&root])?;
        Ok(())
    }).unwrap();
    p.push_low(tool_call_events("dispatch-lead","subagent",json!({
        "task":"Lead synthetic task", "kind":"lead", "context":"fresh"
    })));
    p.push_low(vec![ModelEvent::TextDelta{text:"main delegated".into()}]);
    p.push_med(tool_call_events("dispatch-member","subagent",json!({
        "task":"Synthetic member holds an active turn", "kind":"resident", "context":"fresh", "tier":"high"
    })));
    p.push_med(vec![ModelEvent::TextDelta{text:"lead finished independently".into()}]);
    let cancelled = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    p.high_scripts.lock().unwrap().push_back(ScriptAction::Hang {
        cancelled: cancelled.clone(), started: Some(started.clone())
    });
    send(&f,&sid,"stop-tree").await;
    let lead = wait_for_ultra_card(&f,&sid,"lead").await;
    let member = wait_for_ultra_card(&f,&lead,"resident").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !started.load(Ordering::SeqCst) || f.events(&lead, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("lead ended its first turn, member still running");
    assert!(!cancelled.load(Ordering::SeqCst));
    assert_eq!(f.service.session_stop_subagent(json!({"session_id":sid,"subagent_id":lead})).unwrap()["status"],"requested");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !cancelled.load(Ordering::SeqCst) { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.expect("member cancelled");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let phase = f.service.store.read_with(|db| harness_store::team::resident_phase(db,&member)).unwrap();
            if phase.as_deref() == Some("released") { break }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("terminal lead releases its stopped resident");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_claude_mcp_lead_dispatches_readonly_member_on_its_own_turn() {
    exercise_ultra_claude_member(false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_claude_lead_needs_work_resumes_same_resident_native_session() {
    exercise_ultra_claude_member(true).await;
}

async fn exercise_ultra_claude_member(resident: bool) {
    let f = Fixture::new();
    let script = f._dir.path().join("synthetic-ultra-depth.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';
import { pathToFileURL } from 'node:url';
const emit = (x) => console.log(JSON.stringify(x));
const resident = RESIDENT_TEST_MODE;
let initializedNative = null;

readline.createInterface({input:process.stdin}).on('line', async line => {
  const r=JSON.parse(line), p=r.params??{};
  if(r.op==='initialize'){
    initializedNative = p.session_id ?? null;
    emit({type:'response', id:r.id, ok:true, result:{state:'Idle',selfcheck:{sdk:{available:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
    return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if(r.op!=='send_turn')return;
  const id=p.model;
  let stage='request envelope';
  let text='';
  let failure;
  try {
  const server=p.mcp_servers.harness;
  const env=server.env;
  const post=async (tool,args)=>{
    const response=await fetch(env.HARNESS_MCP_ENDPOINT,{method:'POST',
      headers:{'Content-Type':'application/json','X-Harness-Mcp-Token':env.HARNESS_MCP_TOKEN,
        'X-Harness-Mcp-Catalog':env.HARNESS_MCP_CATALOG},
      body:JSON.stringify({tool,arguments:args})});
    return response.json();
  };
  const prompt=JSON.stringify(p.prompt);
  if(p.model==='synthetic-root'){
    const rework=prompt.match(/REWORK:([a-zA-Z0-9_-]+)/);
    if (prompt.includes('<task-notification>')) {
      text='root received lead report';
    } else if (resident && rework) {
      stage='root asks lead for rework';
      const reply=await post('subagent',{task:'LEAD_REWORK',resume:rework[1]});
      if(!reply.ok)throw Error(reply.output);
      text='root resumed lead';
    } else {
      stage='root dispatches lead';
      const acceptance=resident ? {team_card:{acceptance:{kind:'named_test',command:'echo synthetic-check',cwd:'.'}}} : {};
      const reply=await post('subagent',{task:'Synthetic lead objective',kind:'lead',context:'fresh',allow_write:resident,...acceptance});
      if(!reply.ok)throw Error(reply.output);
      text='root admitted lead';
    }
  } else if(p.model==='synthetic-lead' && prompt.includes('<task-notification>')) {
    stage='lead reads result';
    if(!prompt.includes('member completed') && !prompt.includes('resumed same native')) throw Error('missing member result in lead wake');
    text='lead consumed member report';
  } else if(p.model==='synthetic-lead' && resident && prompt.includes('LEAD_REWORK')){
    stage='lead resumes previously submitted resident';
    const resumed=await post('subagent',{task:'RESIDENT_FOLLOW_UP',resume:'synthetic-helper'});
    if(!resumed.ok)throw Error(resumed.output);
    text='lead resumed resident';
  } else if(p.model==='synthetic-lead'){
    if(env.HARNESS_DISABLE_SUBAGENT!=='false'||!p.team_updates_endpoint)throw Error('lead lost MCP capability');
    stage='lead reads pinned catalog';
    // Exercise the same MCP JSON-RPC handler and authenticated loopback GET
    // without launching an extra Node process and waiting synchronously on its stdio.
    const {createMcpHandler}=await import(pathToFileURL(server.args[0]).href);
    const listed=await createMcpHandler(env)({jsonrpc:'2.0',id:1,method:'tools/list'});
    if(listed.error)throw Error(listed.error.message);
    const catalog=listed.result.tools;
    const kinds=catalog.find(t=>t.name==='subagent').inputSchema.properties.kind.enum;
    if(JSON.stringify(kinds)!=='["one_shot","resident"]')throw Error('wrong lead catalog');
    stage='lead rejects a nested lead';
    const forbidden=await post('subagent',{task:'Invalid nested leader',kind:'lead',context:'fresh'});
    if(forbidden.ok)throw Error('lead granted another lead');
    stage='lead dispatches member';
    const reply=await post('subagent',{task:'Synthetic member objective',name:'synthetic-helper',kind:resident?'resident':'one_shot',context:'fresh',tier:'xhigh',allow_write:false});
    if(!reply.ok)throw Error(reply.output);
    text='lead admitted member';
  } else if (p.model==='synthetic-member') {
    if(env.HARNESS_DISABLE_SUBAGENT!=='true'||env.HARNESS_READONLY!=='true')throw Error('unexpected member environment');
    if (resident && prompt.includes('RESIDENT_FOLLOW_UP')) {
      stage='resident reuses the original native session';
      if (p.team_resume !== true || (p.session_id ?? initializedNative) !== id) {
        throw Error('resident did not resume the same native session: ' + JSON.stringify({resume:p.session_id, initializedNative}));
      }
      text='resumed same native';
    } else {
    stage='member rejects a third layer';
    const denied=await post('subagent',{task:'Invalid third layer',kind:'one_shot',context:'fresh'});
    if(denied.ok)throw Error('member dispatched third layer');
    stage='member publishes result';
    const result=await post('team',{action:'post_fact',text:'SYNTHETIC_DEPTH_OK'});
    if(!result.ok)throw Error(result.output);
    text='member completed';
    }
  }
  } catch(error){
    failure=`${id}, ${stage}: ${error.message}`;
    console.error(failure);
    text=failure;
  }
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:id,uuid:'u',message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'turn_completed',data:{session_id:id,is_error:!!failure,error:failure}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#.replace("RESIDENT_TEST_MODE",if resident {"true"} else {"false"})).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script), auto_strip_tail_on_idle: false, ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry { id:"mock-claude".into(), kind:"claude-bridge".into(),
        base_url:"cli://mock-claude".into(), models:vec!["synthetic-root".into(),"synthetic-lead".into(),"synthetic-member".into()],
        has_key:true, provider:None });
    for (tier,model) in [("high","synthetic-root"),("med","synthetic-lead"),("xhigh","synthetic-member")] {
        f.service.tier_set(&f.admin, command(&format!("set-{tier}"), json!({"scope":"machine","tier":tier,
            "primary":{"provider_id":"mock-claude","model_id":model,"default_thinking":"medium"}}))).await.unwrap();
    }
    let sid=f.service.session_create(&f.admin,command("create-sdk-ultra", json!({"workspace_id":"isolated",
        "baseline_tier":"high","ultra":true,"policy_id":"auto_approve",
        "features_override":{"enable_rationale":false,"enable_prefetch":false}}))).unwrap()["session_id"].as_str().unwrap().to_owned();
    send(&f,&sid,"real-mcp-synthetic-sdk").await;
    let lead=wait_for_ultra_card(&f,&sid,"lead").await;
    let member=wait_for_ultra_card(&f,&lead,if resident {"resident"} else {"one_shot"}).await;
    // The completion can wake the root before this test observes its first run.
    // Assert the admission milestone, not whichever response finalized last.
    f.finalized(&sid).await;
    assert!(f.events(&sid, "message.finalized").iter().any(|event| event["text"] == "root admitted lead"));
    tokio::time::timeout(Duration::from_secs(10),async {
        loop {
            if f.service.store.read_with(|db| Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM team_fact WHERE producer=?1 AND body='SYNTHETIC_DEPTH_OK')",
                [&member],|r| r.get::<_,bool>(0))?)).unwrap() { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("readonly member posted its result");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.events(&lead,"message.finalized").iter().any(|e| e["text"]=="lead consumed member report") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("Claude lead received the same member completion through its bridge");
    if resident {
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.service.registry.subagent_runs.lock().unwrap().contains_key(&lead) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("first lead job completed before rework");
        let (job_state, card_state, phase) = f.service.store.read_with(|db| {
            let (job,card): (String,String)=db.query_row(
                "SELECT state,card_state FROM team_cards WHERE child=?1",[&lead],|r| Ok((r.get(0)?,r.get(1)?)))?;
            Ok((job,card,harness_store::team::resident_phase(db,&member)?))
        }).unwrap();
        assert_eq!(job_state,"succeeded");
        assert_eq!(card_state,"needs_work","the lead returned without passing its frozen check");
        assert_eq!(phase.as_deref(),Some("standby"));
        assert!(bridge.claude_session_id(&member).is_none(),"standby does not keep a bridge worker");
        let native = super::checkpoints::load_backend_resume(&f.service.store,"claude-bridge",&member);
        assert_eq!(native.as_deref(),Some("synthetic-member"));
        f.service.turn_send(&f.admin, command("rework-sdk-ultra",json!({"session_id":sid,"skip_prefetch":true,
            "content":[{"type":"text","text":format!("REWORK:{lead}")}]}))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !f.events(&member,"message.finalized").iter().any(|e| e["text"]=="resumed same native") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("second lead job resumed the original resident native thread");
        assert_eq!(super::checkpoints::load_backend_resume(&f.service.store,"claude-bridge",&member),native);
        assert_eq!(f.events(&lead,"subagent.started").iter().filter(|e| e["child_id"]==member).count(),2);
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test]
async fn ultra_nested_write_approval_still_reaches_the_main_session() {
    let (f,_,sid) = setup_tiered_fixture("prompt").await;
    let root_permissions = &f.service.permissions;
    let lead = root_permissions.for_background_child(&sid, "fixture-lead");
    let member = lead.for_background_child("fixture-lead", "fixture-member");
    let (id, receipt, _) = member.request_permission("fixture-member", "write-probe", "write", json!({"path":"synthetic.txt"})).unwrap();
    let notices = f.events(&sid,"permission.requested");
    assert_eq!(notices[0]["permission_id"],id);
    assert_eq!(notices[0]["background_child_id"],"fixture-member");
    f.service.permission_reply(&f.admin, command("allow-nested-write",
        json!({"permission_id":id,"decision":"once"}))).unwrap();
    assert_eq!(receipt.await.unwrap().as_str(),"once");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_member_result_wakes_the_idle_direct_lead_before_reporting_to_main() {
    let (f,p,sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",[&root])?;
        Ok(())
    }).unwrap();
    p.push_low(tool_call_events("dispatch-lead","subagent",json!({
        "task":"Lead synthetic interface work", "kind":"lead", "context":"fresh"
    })));
    p.push_low(vec![ModelEvent::TextDelta{text:"Main dispatched".into()}]);
    p.push_med(tool_call_events("dispatch-member","subagent",json!({
        "task":"Check synthetic contract", "kind":"one_shot", "context":"fresh", "tier":"high"
    })));
    p.push_med(vec![ModelEvent::TextDelta{text:"Lead ended initial turn".into()}]);
    let release=Arc::new(tokio::sync::Notify::new());
    p.high_scripts.lock().unwrap().push_back(ScriptAction::Wait(release.clone(),
        vec![ModelEvent::TextDelta{text:"SYNTHETIC_LATE_MEMBER_RESULT".into()}]));
    let wake_release=Arc::new(tokio::sync::Notify::new());
    p.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(wake_release.clone(),
        vec![ModelEvent::TextDelta{text:"SYNTHETIC_INTEGRATED_BY_LEAD".into()}]));
    send(&f,&sid,"idle-lead-wake").await;
    let lead=wait_for_ultra_card(&f,&sid,"lead").await;
    let member=wait_for_ultra_card(&f,&lead,"one_shot").await;
    tokio::time::timeout(Duration::from_secs(10),async {
        while f.events(&lead,"run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("first lead turn ended without waiting in a tool");
    assert!(f.events(&lead,"input.enqueued").iter().all(|e| e["role"]!="system_notification"));
    assert_eq!(f.service.store.read_with(|db| Ok(db.query_row(
        "SELECT state FROM team_cards WHERE child=?1",[&lead],|r| r.get::<_,String>(0))?)).unwrap(),"running");
    assert!(!f.service.store.read_with(|db| Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM job_notification WHERE session_id=?1 AND json_extract(payload,'$.child_id')=?2)",
        (&sid,&lead),|r|r.get::<_,bool>(0))?)).unwrap(),"main should not receive the lead's initial report");

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(10),async {
        while !f.events(&lead,"input.enqueued").iter().any(|e| e["role"]=="system_notification") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("member result enqueued directly to lead");
    assert!(f.service.store.read_with(|db| harness_store::team::lead_has_pending_members(db,&lead)).unwrap(),
        "enqueueing a result is not the same as the lead processing it");
    wake_release.notify_one();
    let receipt = tokio::time::timeout(Duration::from_secs(10),async {
        loop {
            let result=f.service.store.read_with(|db| Ok(db.query_row(
                "SELECT (SELECT delivered_at FROM job_notification WHERE session_id=?1 AND json_extract(payload,'$.child_id')=?2),
                        (SELECT json_extract(payload,'$.output') FROM job_notification WHERE session_id=?3 AND json_extract(payload,'$.child_id')=?1)",
                (&lead,&member,&sid), |r| Ok((r.get::<_,Option<i64>>(0)?,r.get::<_,Option<String>>(1)?)))?)).unwrap();
            if let (Some(delivered),Some(output))=result {break (delivered,output);}
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.expect("the direct lead processes the report and then main receives its final report");
    assert!(receipt.0>0);
    assert_eq!(receipt.1,"SYNTHETIC_INTEGRATED_BY_LEAD");
    let notices:Vec<_>=f.events(&lead,"input.enqueued").into_iter().filter(|e| e["role"]=="system_notification").collect();
    assert_eq!(notices.len(),1);
    assert_eq!(notices[0]["notification"]["child_id"],member);
    let requests=p.take_requests();
    assert!(requests.iter().filter(|r|r.session_id.as_str()==lead)
        .flat_map(|r|&r.messages).flat_map(|m|&m.blocks).any(|b|matches!(b,
            Block::Text{text} if text.contains("<task-notification>") && text.contains("SYNTHETIC_LATE_MEMBER_RESULT"))));
    assert!(f.events(&sid,"input.enqueued").iter().all(|e|e["notification"]["child_id"]!=member));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_api_resident_first_resume_request_keeps_transcript_and_delivers_standby_updates() {
    let (f,p,sid) = setup_tiered_fixture("auto_approve").await;
    let root = sid.clone();
    f.service.store.write_with(move |tx,_| {
        tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",[&root])?;
        Ok(())
    }).unwrap();
    let start = Arc::new(tokio::sync::Notify::new());
    let follow_up = Arc::new(tokio::sync::Notify::new());
    p.push_low(tool_call_events("dispatch-lead","subagent",json!({"task":"Lead fixture","kind":"lead"})));
    p.push_low(vec![ModelEvent::TextDelta{text:"main delegated".into()}]);
    p.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(start.clone(),
        tool_call_events("dispatch-resident","subagent",json!({"task":"Read synthetic contract","kind":"resident","name":"shell","tier":"high",
            "team_card":{"needs":{"producer":"fixture-ui","key":"ui-shell","paths":["types.ts","settings.ts"]}}}))));
    p.med_scripts.lock().unwrap().push_back(ScriptAction::Wait(follow_up.clone(),
        tool_call_events("resume-resident","subagent",json!({"task":"Verify next contract revision","resume":"shell"}))));
    p.push_med(vec![ModelEvent::TextDelta{text:"lead followed up".into()}]);
    p.push_high(vec![ModelEvent::TextDelta{text:"RESIDENT_FIRST_REPLY".into()}]);
    p.push_high(vec![ModelEvent::TextDelta{text:"RESIDENT_NEXT_REPLY".into()}]);
    send(&f,&sid,"resident-api-board").await;
    let lead = wait_for_ultra_card(&f,&sid,"lead").await;
    let lead_fixture = lead.clone();
    f.service.store.write_with(move |tx,_| {
        use harness_store::{job_notifications::BackgroundSubagentJob,team::{TeamCardSpec,TeamKind}};
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('fixture-ui','session',0)",[])?;
        tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
          SELECT 'fixture-ui',workspace_id,id,'fixture','fixture','fixture','{}','{}','{}','idle',0,0 FROM session WHERE id=?1",[&lead_fixture])?;
        // Source of the recorded writes, not an additional member task for the fake lead.
        BackgroundSubagentJob { id:"fixture-ui-job".into(),parent:lead_fixture,child:"fixture-ui".into(),call:"fixture-ui-call".into(),
            origin_run:"fixture-ui-run".into(),team:Some(TeamCardSpec{task:"Producer fixture".into(),needs:None,acceptance:None}) }
            .insert_with_kind(tx,1,TeamKind::Review)?;
        Ok(())
    }).unwrap();
    start.notify_one();
    let child = wait_for_ultra_card(&f,&lead,"resident").await;
    let phase = || f.service.store.read_with(|db| harness_store::team::resident_phase(db,&child)).unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while phase().as_deref()!=Some("standby") || f.service.registry.subagent_runs.lock().unwrap().contains_key(&child) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("resident reached standby while lead is still running");
    let first_count = || p.requests.lock().unwrap().iter().filter(|r| r.session_id.as_str()==child).count();
    assert_eq!(first_count(),1);
    f.service.store.write_with(|tx,_| harness_store::team::post_fact(tx,"fixture-ui",Some("ui-shell"),"STANDBY_FACT",None)).unwrap();
    for path in ["types.ts","settings.ts"] {
        use harness_store::RecordFileChangeRequest;
        use harness_types::{ChangeId,EventId,SessionId,WorkspaceId};
        f.service.store.record_file_change(RecordFileChangeRequest{
            change_id:ChangeId::new(format!("fixture-change-{path}")),event_id:EventId::new(format!("fixture-event-{path}")),
            workspace_id:WorkspaceId::new("isolated"),session_id:SessionId::new("fixture-ui"),call_id:None,source_checkpoint_id:None,
            path_display:path.into(),path_key:path.into(),operation:"replace".into(),before_bytes:Some(b"v1".to_vec()),
            after_bytes:Some(b"v2".to_vec()),unified_diff:String::new(),phase:"applied".into(),at_ms:1,
        }).unwrap();
    }
    assert_eq!(phase().as_deref(),Some("standby"));
    assert_eq!(first_count(),1,"board changes do not dispatch another request");
    follow_up.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.service.registry.subagent_runs.lock().unwrap().contains_key(&lead) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("lead finished its second member report");
    let requests = p.take_requests();
    let own = requests.iter().filter(|r| r.session_id.as_str()==child).collect::<Vec<_>>();
    assert_eq!(own.len(),2);
    assert_ne!(own[0].run_id,own[1].run_id);
    assert_eq!(own[0].provider_id,own[1].provider_id);
    assert_eq!(own[0].model_id,own[1].model_id);
    assert_eq!(own[0].tier,own[1].tier);
    assert!(own[1].messages.iter().flat_map(|m|&m.blocks)
        .any(|b|matches!(b,Block::Text{text} if text.contains("RESIDENT_FIRST_REPLY"))),"prior API transcript must survive");
    assert_eq!(team_note_count(own[0],"STANDBY_FACT"),0);
    assert_eq!(team_note_count(own[1],"STANDBY_FACT"),1);
    assert_eq!(team_note_count(own[1],"contract_changed"),1);
    assert_eq!(team_note_count(own[1],"settings.ts"),1);
    assert_eq!(team_note_count(own[1],"types.ts"),1);
    let board=f.service.session_subagents(json!({"session_id":sid,"include_team_board":true})).unwrap();
    let card=board["team_board"]["cards"].as_array().unwrap().iter().find(|card| card["child"]==child).unwrap();
    assert_eq!(card["resident_phase"],"standby");
    assert_eq!(card["card_state"],"ready_to_verify","finishing is not acceptance");
    assert_eq!(f.service.session_stop_subagent(json!({"session_id":sid,"subagent_id":lead})).unwrap()["status"],"requested");
    assert_eq!(phase().as_deref(),Some("released"));
}

#[harness_fixture_test::test]
async fn ultra_stopping_failed_lead_releases_standby_resident_without_an_actor() {
    let (f,_,sid) = setup_tiered_fixture("auto_approve").await;
    seed_card(&f,&sid);
    f.service.store.write_with(|tx,_| {
        use harness_store::{job_notifications::BackgroundSubagentJob,team::{TeamCardSpec,TeamKind}};
        tx.execute("UPDATE team_card SET kind='lead' WHERE child='author'",[])?;
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('standby','session',0)",[])?;
        tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
            SELECT 'standby',workspace_id,id,'fixture','fixture','fixture','{}','{}','{}','idle',0,0 FROM session WHERE id='author'",[])?;
        BackgroundSubagentJob { id:"standby-job".into(),parent:"author".into(),child:"standby".into(),call:"child-call".into(),
            origin_run:"child-run".into(),team:Some(TeamCardSpec{task:"Review synthetic result".into(),needs:None,acceptance:None}) }
            .insert_with_kind(tx,1,TeamKind::Resident)?;
        tx.execute("UPDATE job SET state='succeeded' WHERE id='standby-job'",[])?;
        tx.execute("UPDATE job SET state='failed' WHERE id='author-job'",[])?;
        Ok(())
    }).unwrap();
    let phase = || f.service.store.read_with(|db| harness_store::team::resident_phase(db,"standby")).unwrap();
    assert_eq!(phase().as_deref(),Some("standby"));
    assert_eq!(f.service.session_stop_subagent(json!({"session_id":sid,"subagent_id":"author"})).unwrap()["status"],"requested");
    assert_eq!(phase().as_deref(),Some("released"));
    assert_eq!(f.events(&sid,"team.changed").len(),1);
}
