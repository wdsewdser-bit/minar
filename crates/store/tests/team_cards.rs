use harness_store::{apply_migrations, job_notifications::{BackgroundSubagentJob, settle_background_subagent_in_tx}, team::{self,TeamCardSpec,TeamNeed}};
use rusqlite::Connection;
use serde_json::{json,Value};

fn db() -> Connection {
    let mut c = Connection::open_in_memory().unwrap();
    apply_migrations(&mut c).unwrap();
    c.execute("INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES ('ws','synthetic','synthetic',0)",[]).unwrap();
    session(&c,"owner",None);
    c
}

fn session(c:&Connection,id:&str,parent:Option<&str>) {
    c.execute("INSERT INTO stream(id,kind,last_seq) VALUES (?1,'session',0)",[id]).unwrap();
    c.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
        VALUES (?1,'ws',?2,'fixture','fixture','fixture','{}','{}',json_object('subagent_name','label-'||?1),'idle',0,0)",
        (id,parent)).unwrap();
}

// The production insert_child_session calls this job insert inside its own writer transaction.
fn job(c:&mut Connection,run:&str,child:&str,need:Option<(&str,&str)>) -> BackgroundSubagentJob {
    let tx=c.transaction().unwrap(); session(&tx,child,Some("owner"));
    let j=spec(run,child,need); j.insert(&tx,0).unwrap(); tx.commit().unwrap(); j
}
fn spec(run:&str,child:&str,need:Option<(&str,&str)>) -> BackgroundSubagentJob {
    BackgroundSubagentJob{id:format!("job-{child}"),parent:"owner".into(),child:child.into(),call:format!("call-{child}"),origin_run:run.into(),
        team:Some(TeamCardSpec{task:format!("Task {child}"),needs:need.map(|(producer,key)| TeamNeed{producer:producer.into(),key:key.into()})})}
}
fn publish(c:&mut Connection,producer:&str,key:Option<&str>,text:&str,e:Option<i64>)->Value{
    let tx=c.transaction().unwrap(); let fact=team::post_fact(&tx,producer,key,text,e).unwrap(); tx.commit().unwrap();fact
}

#[test]
fn admission_and_job_are_atomic_and_non_team_jobs_do_not_get_cards() {
    let mut c=db(); job(&mut c,"run-1","p",None);
    let tx=c.transaction().unwrap(); session(&tx,"bad",Some("owner"));
    let j=spec("run-2","bad",Some(("label-p","schema")));
    assert!(j.insert(&tx,0).is_err(), "producer belongs to an older team"); drop(tx);
    for table in ["job","session","team_card"] {
        let n:i64=c.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get(0)).unwrap();
        assert_eq!(n, if table=="session"{2}else{1},"{table}");
    }
    let tx=c.transaction().unwrap();session(&tx,"plain",Some("owner"));
    let mut j=spec("run-1","plain",None);j.team=None;j.insert(&tx,0).unwrap();tx.commit().unwrap();
    assert!(team::team_for_child(&c,"plain").unwrap().is_none());
}

#[test]
fn only_named_recipient_gets_offer_and_reading_does_not_acknowledge() {
    let mut c=db();job(&mut c,"run-1","p",None);
    job(&mut c,"run-1","consumer",Some(("label-p","schema")));
    job(&mut c,"run-1","unrelated",None);
    let first=publish(&mut c,"p",None,"synthetic change",None);
    assert_eq!(first["route"],"contract"); assert_eq!(first["key"],"schema"); assert_eq!(first["evidence"], "no evidence attached");
    let wrong=publish(&mut c,"p",Some("schemas"),"misspelled",None);
    assert_eq!(wrong["route"],"direct_owner");
    let v=team::read_board(&c,"run-1","unrelated").unwrap(); assert_eq!(v["facts"],json!([]));
    assert!(team::offer(&c,"unrelated").unwrap().is_none());
    let offered=team::offer(&c,"consumer").unwrap().unwrap();
    assert!(offered.text.contains("synthetic change") && offered.text.contains("no evidence attached"));
    assert!(!offered.text.contains("misspelled"));
    assert_eq!(team::offer(&c,"consumer").unwrap().unwrap(),offered);
    let v=team::read_root(&c,"owner","run-1").unwrap(); assert_eq!(v["facts"][0]["sent_recipients"],0);
    let tx=c.transaction().unwrap(); team::advance(&tx,"consumer",offered.through).unwrap();tx.commit().unwrap();
    assert!(team::offer(&c,"consumer").unwrap().is_none());
    let v=team::read_root(&c,"owner","run-1").unwrap();assert_eq!(v["facts"][0]["sent_recipients"],1);
}

#[test]
fn ambiguous_or_missing_key_reaches_owner_once_without_an_extra_wake() {
    let mut c=db();let j=job(&mut c,"old-run","p",None);
    job(&mut c,"old-run","c1",Some(("p","red")));job(&mut c,"old-run","c2",Some(("p","blue")));
    assert_eq!(team::read_board(&c,"old-run","p").unwrap()["publishes"],json!(["blue","red"]));
    let f=publish(&mut c,"p",None,"ambiguous",None);assert_eq!(f["route"],"direct_owner");assert!(f["key"].is_null());
    assert!(team::offer(&c,"c1").unwrap().is_none());
    let after_wake=team::read_root(&c,"owner","notice-turn").unwrap();assert_eq!(after_wake["facts"][0]["text"],"ambiguous");assert_eq!(after_wake["active"],false);
    // Returning from a later root run cannot hide the actual fallback content in the older notice.
    job(&mut c,"new-run","new",None);
    assert_eq!(team::read_root(&c,"owner","new-run").unwrap()["facts"],json!([]));
    let tx=c.transaction().unwrap();
    assert!(settle_background_subagent_in_tx(&tx,&j,"succeeded",json!({"call_id":"fixture"}),json!({"summary":"done","output":"report"}),2).unwrap());
    tx.commit().unwrap();
    let (n,raw):(i64,String)=c.query_row("SELECT COUNT(*),payload FROM job_notification",[],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
    assert_eq!(n,1);let receipt:Value=serde_json::from_str(&raw).unwrap();
    assert!(receipt["summary"].as_str().unwrap().contains("direct")||receipt["summary"].as_str().unwrap().contains("routed to you"));
    assert!(receipt["output"].as_str().unwrap().contains("ambiguous"));
}

#[test]
fn prior_unmatched_fact_stays_owner_only_and_ordered_pages_are_not_lost() {
    let mut c=db();job(&mut c,"a","p",None);
    let f=publish(&mut c,"p",Some("schema"),"already published",None);assert_eq!(f["route"],"direct_owner");
    job(&mut c,"a","c",Some(("p","schema")));
    // The handle has been resolved against an actual source event before passing it to the store.
    c.execute("INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
          VALUES ('synthetic-result','p',7,'tool.state',1,0,'{}')",[]).unwrap();
    for i in 1..10 { publish(&mut c,"p",Some("schema"),&format!("item-{i}"),Some(7)); }
    let first=team::offer(&c,"c").unwrap().unwrap();
    assert_eq!(first.through,9);assert!(!first.text.contains("already published"));
    let tx=c.transaction().unwrap();team::advance(&tx,"c",first.through).unwrap();tx.commit().unwrap();
    let second=team::offer(&c,"c").unwrap().unwrap();assert_eq!(second.through,10);
    assert!(second.text.contains("item-9"));assert!(!second.text.contains("already published"));
    let v=team::read_root(&c,"owner","a").unwrap();assert_eq!(v["facts"][1]["evidence"],team::evidence_handle("p",7));
    assert_ne!(v["facts"][1]["evidence"],team::evidence_handle("c",7));
    assert!(first.text.contains(&team::evidence_handle("p",7)));
    assert_eq!(v["facts"][0]["matching_recipients"],0);assert_eq!(v["facts"][0]["sent_recipients"],0);
    assert_eq!(team::read_board(&c,"a","c").unwrap()["facts"].as_array().unwrap().len(),9);
}

#[test]
fn lone_finished_consumer_does_not_swallow_late_publications() {
    let mut c=db();job(&mut c,"a","p",None);let consumer=job(&mut c,"a","c",Some(("p","red")));
    let tx=c.transaction().unwrap();
    settle_background_subagent_in_tx(&tx,&consumer,"succeeded",json!({"call_id":"done"}),json!({}),0).unwrap();
    tx.commit().unwrap();assert_eq!(team::read_board(&c,"a","p").unwrap()["publishes"],json!([]));
    assert_eq!(publish(&mut c,"p",Some("red"),"late",None)["route"],"direct_owner");
    assert!(team::offer(&c,"c").unwrap().is_none());
    let row=team::read_root(&c,"owner","a").unwrap();
    assert_eq!(row["facts"][0]["matching_recipients"],0);assert_eq!(row["active"],true);
}
