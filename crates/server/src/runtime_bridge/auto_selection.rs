use super::*;
use harness_types::auto_tier::AutoSelection;
/// Last complete assistant response, independently of prefetch being enabled.
pub(super) fn assistant_tail(store:&Store,sid:&str)->String {
 let hash=store.read_with(|c|Ok(c.query_row("SELECT body_hash FROM message WHERE session_id=?1 AND role='assistant' AND complete=1 ORDER BY finalized_seq DESC LIMIT 1",[sid],|r|r.get::<_,String>(0)).ok())).ok().flatten();
 let text=hash.and_then(|h|store.get_blob(&h).ok().flatten()).and_then(|b|serde_json::from_slice::<Message>(&b).ok()).map(|m|message_text(&m)).unwrap_or_default();
 text.chars().rev().take(1500).collect::<String>().chars().rev().collect()
}
pub(super) fn last(store:&Store)->Option<AutoSelection> {
 store.read_with(|c| {let raw:Option<String>=c.query_row("SELECT value_json FROM meta WHERE key='auto_selection:last'",[],|r|r.get(0)).ok();Ok(raw.and_then(|s|serde_json::from_str(&s).ok()))}).ok().flatten()
}
pub(super) fn load(store:&Store,sid:&str)->Option<AutoSelection> {
 store.read_with(|c| {
  let raw:Option<String>=c.query_row("SELECT value_json FROM meta WHERE key=?1",[format!("auto_selection:{sid}")],|r|r.get(0)).ok();
  if let Some(raw)=raw {return Ok(serde_json::from_str(&raw).ok());}
  let row:Option<(String,String)>=c.query_row("SELECT baseline_tier,current_thinking FROM session WHERE id=?1",[sid],|r|Ok((r.get(0)?,r.get(1)?))).ok();
  Ok(row.and_then(|(t,e)|Some(AutoSelection::manual(parse_tier(&t).ok()?,parse_thinking(&e).ok()?))))
 }).ok().flatten()
}
#[cfg(test)]mod tests {
 use super::*;
 use super::super::w11_review_tests::{Fixture,command};
 #[tokio::test(flavor="multi_thread",worker_threads=2)]
 async fn manual_auto_lock_and_new_session_inheritance_are_explicit_and_durable() {
  let f=Fixture::new();let sid=f.create();
  f.service.session_update(&f.admin,command("manual-high",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"baseline_tier":"high","thinking":"high"}}))).await.unwrap();
  let s=load(&f.service.store,&sid).unwrap();assert!(!s.tier_auto&&!s.effort_auto);assert_eq!(s.baseline_effort,ThinkingLevel::High);
  let mut automatic=s.clone();automatic.effort_auto=true;
  f.service.session_update(&f.admin,command("automatic",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"auto_tier_selection":automatic}}))).await.unwrap();
  assert!(load(&f.service.store,&sid).unwrap().effort_auto);
  let created=f.service.session_create(&f.admin,command("inherit-auto",json!({"workspace_id":"isolated","inherit_auto_selection":true}))).unwrap();
  let sid2=created["session_id"].as_str().unwrap();assert_eq!(load(&f.service.store,sid2).unwrap(),automatic);
  f.service.session_update(&f.admin,command("lock",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"thinking":"high"}}))).await.unwrap();
  let locked=load(&f.service.store,&sid).unwrap();assert!(!locked.effort_auto);assert_eq!(locked.baseline_effort,ThinkingLevel::High);
  let created=f.service.session_create(&f.admin,command("inherit-manual",json!({"workspace_id":"isolated","inherit_auto_selection":true}))).unwrap();assert_eq!(load(&f.service.store,created["session_id"].as_str().unwrap()).unwrap(),locked);
  assert!(!load(&f.restart().store,&sid).unwrap().effort_auto);
 }
}
