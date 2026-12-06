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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
