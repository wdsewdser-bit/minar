use super::*;
use super::w11_review_tests::{Fixture,command};
async fn send(f:&Fixture,sid:&str,id:&str) {
 let count=f.events(sid,"run.finished").len();
 f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:format!("answer {id}")}]);
 f.service.turn_send(&f.admin,command(id,json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":id}]}))).await.unwrap();
 tokio::time::timeout(Duration::from_secs(5),async {while f.events(sid,"run.finished").len()==count {tokio::time::sleep(Duration::from_millis(10)).await;}}).await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_revert_undoes_latest_turn_then_single_turn_to_empty() {
 let f=Fixture::new();let sid=f.create();send(&f,&sid,"first").await;send(&f,&sid,"second").await;
 for (id,remaining) in [("undo-second",1),("undo-first",0)] {
  f.service.session_context_mutate(&f.admin,"session.revert",command(id,json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only"}))).await.unwrap();
  let timeline=f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();assert_eq!(timeline["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="user").count(),remaining);
 }
 let seq=f.seq(&sid);let error=f.service.session_context_mutate(&f.admin,"session.revert",command("empty",json!({"session_id":sid,"expected_seq":seq,"mode":"context_only"}))).await.unwrap_err();assert_eq!(error.message,"NOTHING_TO_REVERT");assert_eq!(f.seq(&sid),seq);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_checkpoint_noop_emits_no_events_and_no_checkpoint() {
 let f=Fixture::new();let sid=f.create();send(&f,&sid,"one").await;
 let cp=f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();assert!(cp.is_string(),"{cp}");let seq=f.seq(&sid);let cps=f.events(&sid,"checkpoint.sealed").len();
 for mode in ["context_only","files_only","both"] {
  let error=f.service.session_context_mutate(&f.admin,"session.revert",command(mode,json!({"session_id":sid,"expected_seq":seq,"mode":mode,"target_checkpoint_id":cp}))).await.unwrap_err();assert_eq!(error.message,"NOTHING_TO_REVERT");assert_eq!(f.seq(&sid),seq);assert_eq!(f.events(&sid,"checkpoint.sealed").len(),cps);
 }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_user_boundary_applies_to_files_and_context_independently() {
 let f=Fixture::new();let sid=f.create();send(&f,&sid,"first").await;
 let root=f.service.resolve_workspace_path("isolated").unwrap();
 let second;
 {
  let mut gateway=ToolGateway::new(&root,f.service.store.clone(),HarnessFeatures::vanilla_classic());gateway.attach_session(WorkspaceId::new("isolated"),SessionId::new(&sid));
  gateway.write("revert-target.txt","before",harness_tools::WriteOptions::default()).unwrap();
 }
 send(&f,&sid,"second").await;second=f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap()["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="user").last().unwrap()["message_id"].clone();
 {
  let mut gateway=ToolGateway::new(&root,f.service.store.clone(),HarnessFeatures::vanilla_classic());gateway.attach_session(WorkspaceId::new("isolated"),SessionId::new(&sid));gateway.write("revert-target.txt","after",harness_tools::WriteOptions{force:true,..Default::default()}).unwrap();
 }
 f.service.session_context_mutate(&f.admin,"session.revert",command("files-before-second",json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"files_only","before_message_id":second}))).await.unwrap();assert_eq!(std::fs::read_to_string(root.join("revert-target.txt")).unwrap(),"before");
 let timeline=f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();assert_eq!(timeline["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="user").count(),2);
 f.service.session_context_mutate(&f.admin,"session.revert",command("context-before-second",json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"context_only","before_message_id":second}))).await.unwrap();assert_eq!(f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap()["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="user").count(),1);
}
