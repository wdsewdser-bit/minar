use super::*;
use std::time::Duration;
use harness_providers::{ClaudeBridge,ClaudeBridgeConfig};

// 已接受回退 → 中途停止 → 白名单失活 → 下一回合自动新会话加完整前缀。
// Accepted rewind -> stop mid-turn -> lost whitelist -> new conversation with complete prefix.
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn rewind_then_stop_then_send_self_heals_with_durable_warning(){
    let f=super::w11_review_tests::Fixture::new();
    let script=f._dir.path().join("fake-claude.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';
let n=0;const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',line=>{
const r=JSON.parse(line),p=r.params??{};
if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',warnings:[]}}});return;}
emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
if(r.op==='send_turn'||r.op==='rewind'){
 if(p.prompt.includes('HANG_W16D'))return;
 const anchor='anchor-'+(++n);emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'fake-'+process.pid,uuid:anchor,message:{content:[{type:'text',text:'done'}]}}});
 emit({type:'event',event:'turn_completed',data:{session_id:'fake-'+process.pid,safe_rewind_anchor:anchor,is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
}
});
"#).unwrap();
    let bridge=Arc::new(ClaudeBridge::new(ClaudeBridgeConfig{bridge_script:Some(script),rpc_timeout:Duration::from_millis(100),shutdown_timeout:Duration::from_millis(10),auto_strip_tail_on_idle:false,..Default::default()}));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry{id:"test".into(),kind:"claude-bridge".into(),base_url:"cli://fixture".into(),models:vec!["one".into()],has_key:true,provider:None});
    let sid=f.create();
    f.service.turn_send(&f.admin,super::w11_review_tests::command("seed-w16d",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed context"}]}))).await.unwrap();
    f.finalized(&sid).await;
    let cp=f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    f.service.session_context_mutate(&f.admin,"session.revert",super::w11_review_tests::command("rewind-w16d",json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":"context_only"}))).await.unwrap();
    f.service.turn_send(&f.admin,super::w11_review_tests::command("hang-w16d",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"HANG_W16D"}]}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5),async{while bridge.active_turn_run_id(&sid).is_none(){tokio::task::yield_now().await;}}).await.unwrap();
    let run=bridge.active_turn_run_id(&sid).unwrap();
    f.service.turn_interrupt(&f.admin,super::w11_review_tests::command("stop-w16d",json!({"session_id":sid,"run_id":run,"reason":"user_stop"}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5),async{while f.events(&sid,"run.finished").len()<2{tokio::task::yield_now().await;}}).await.unwrap();
    // 停止后模拟桥接进程回收，保留未 ACK 的已接受激活 / Reap bridge after stop; retain the unacknowledged accepted activation.
    bridge.close_session(&sid);
    assert!(pending_backend_context(&f.service.store,&sid,"claude-bridge").unwrap().is_some());
    f.service.turn_send(&f.admin,super::w11_review_tests::command("resume-w16d",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8),async{while f.events(&sid,"run.finished").len()<3{tokio::task::yield_now().await;}}).await.unwrap();
    assert_eq!(f.events(&sid,"run.finished").last().unwrap()["status"],"succeeded");
    assert!(f.events(&sid,"provider.warning").iter().any(|v|v["code"]=="REWIND_RECOVERED"));
    assert!(!f.events(&sid,"provider.warning").iter().any(|v|v["message"].as_str().is_some_and(|m|m.contains("此前对话历史对该后端不可见"))));
    assert!(pending_backend_context(&f.service.store,&sid,"claude-bridge").unwrap().is_none());
    bridge.close_session(&sid);
}
// 管理权限和秘密存储边界保持不变 / Manage authorization and env-name-only secret storage remain unchanged.
#[tokio::test]
async fn provider_save_requires_manage_preserves_config_and_checks_immediately(){
    let f=super::w11_review_tests::Fixture::new();let path=f._dir.path().join("config.json");
    std::fs::write(&path,r#"{"schema_version":16,"lan":{"enabled":true,"addresses":["10.0.0.2"]},"extra":"keep"}"#).unwrap();
    f.service.registry.configure_catalog(path.clone(),vec![]);
    let params=json!({"provider":{"id":"fixture","kind":"chat_completions","base_url":"http://127.0.0.1:1/v1","api_key_env":"HARNESS_KEY_W16D_UNSET","models":["fixture-flash"]}});
    let mut guest=f.admin.clone();guest.scopes=vec![harness_types::DeviceScope::Read];
    let original=std::fs::read_to_string(&path).unwrap();assert!(f.service.provider_save(&guest,params.clone()).await.is_err());assert_eq!(std::fs::read_to_string(&path).unwrap(),original);
    let state=f.service.provider_save(&f.admin,params).await.unwrap();assert_eq!(state["available"],false);assert!(state["reason"].as_str().unwrap().contains("HARNESS_KEY_W16D_UNSET"));assert!(state["checked_at_ms"].is_number());
    let saved:Value=serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();assert_eq!(saved["extra"],"keep");assert_eq!(saved["lan"]["addresses"][0],"10.0.0.2");assert_eq!(saved["providers"][0]["api_key_env"],"HARNESS_KEY_W16D_UNSET");assert!(saved["providers"][0].get("api_key").is_none());
}

// /models 成功不证明可对话；401 置灰，显式检测仅清回待验证，不发对话探测。
// Successful model discovery is not chat authorization; 401 disables selection, recheck returns to unverified without chat probes.
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn actual_auth_failure_disables_provider_and_recheck_only_fetches_models(){
    use std::io::{Read,Write};
    let f=super::w11_review_tests::Fixture::new();let sid=f.create();
    let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let addr=listener.local_addr().unwrap();
    let worker=std::thread::spawn(move||{for _ in 0..2 {let(mut s,_)=listener.accept().unwrap();let mut b=[0;8192];let n=s.read(&mut b).unwrap();assert!(String::from_utf8_lossy(&b[..n]).starts_with("GET /v1/models "));let body=r#"{"data":[{"id":"flash"}]}"#;write!(s,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();}});
    let p=harness_providers::catalog::ProviderConfig{id:"command".into(),kind:"chat_completions".into(),base_url:format!("http://{addr}/v1"),api_key_env:"PATH".into(),models:vec![]};
    f.service.registry.configure_catalog(f._dir.path().join("catalog.json"),vec![p]);
    let checked=f.service.registry.check_provider("command").await.unwrap();assert_eq!(checked["connectivity"],"reachable");assert_eq!(checked["conversation_status"],"unverified");
    let fingerprint=f.service.registry.catalog.fingerprint("command");
    f.service.registry.catalog.observe("command",&fingerprint,&Err(harness_types::ProviderError::AuthRequired{message:"HTTP 401: expired key".into()}),Some(&f.service.store),&f.service.dispatcher,&sid);
    let disabled=f.service.registry.catalog_list()["items"][0].clone();assert_eq!(disabled["available"],false);assert_eq!(disabled["conversation_status"],"auth_invalid");assert!(disabled["reason"].as_str().unwrap().contains("command"));assert!(disabled["reason"].as_str().unwrap().contains("重新检测"));assert!(f.events(&sid,"provider.warning").iter().any(|v|v["code"]=="PROVIDER_AUTH_INVALID"));
    let restored=f.service.registry.recheck_provider("command").await.unwrap();assert_eq!(restored["available"],true);assert_eq!(restored["connectivity"],"reachable");assert_eq!(restored["conversation_status"],"unverified");worker.join().unwrap();
}
// 原生 HTTP 401 必须经实际发送路径反馈，不仅是状态辅助函数 / Exercise auth feedback through a real native HTTP request.
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn native_http_401_preserves_input_and_marks_provider_auth_invalid(){
    use std::io::{Read,Write};
    let f=super::w11_review_tests::Fixture::new();let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let addr=listener.local_addr().unwrap();
    let worker=std::thread::spawn(move||{for step in 0..2 {let(mut s,_)=listener.accept().unwrap();let mut b=[0;32768];let n=s.read(&mut b).unwrap();let request=String::from_utf8_lossy(&b[..n]);let (status,body)=if step==0 {assert!(request.starts_with("GET /v1/models "));("200 OK",r#"{"data":[{"id":"one"}]}"#)}else{assert!(request.starts_with("POST /v1/chat/completions "));("401 Unauthorized",r#"{"error":{"message":"API key expired"}}"#)};write!(s,"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();}});
    let provider=harness_providers::catalog::ProviderConfig{id:"test".into(),kind:"chat_completions".into(),base_url:format!("http://{addr}/v1"),api_key_env:"PATH".into(),models:vec!["one".into()]};
    f.service.registry.configure_catalog(f._dir.path().join("catalog.json"),vec![provider]);f.service.registry.check_provider("test").await.unwrap();let sid=f.create();
    f.service.turn_send(&f.admin,super::w11_review_tests::command("auth-401-w16d",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"preserve my message"}]}))).await.unwrap();f.finalized(&sid).await;worker.join().unwrap();
    assert_eq!(f.events(&sid,"run.finished").last().unwrap()["status"],"failed");assert_eq!(f.events(&sid,"input.enqueued")[0]["text"],"preserve my message");
    let state=f.service.registry.catalog_list()["items"][0].clone();assert_eq!(state["available"],false);assert_eq!(state["conversation_status"],"auth_invalid");assert!(state["last_error"].as_str().unwrap().contains("expired"));
}
