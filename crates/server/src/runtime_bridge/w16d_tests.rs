use super::*;
use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};
use std::time::Duration;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_claude_handoff_prefix_survives_resume_and_bridge_restart() {
    use super::w11_review_tests::{command, Fixture};
    let f = Fixture::new();
    let script = f._dir.path().join("prefix-claude.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit=x=>console.log(JSON.stringify(x));
let initPrefix;
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){
   initPrefix=p.system_prompt;
   emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;
 }
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
 if(r.op!=='send_turn')return;
 const text=JSON.stringify({native:p.session_id,initPrefix,turnPrefix:p.system_prompt});
 emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:p.session_id,uuid:'anchor-'+p.prompt,message:{content:[{type:'text',text}]}}});
 emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:text}});
 emit({type:'event',event:'turn_completed',data:{session_id:p.session_id,is_error:false}});
 emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    let prefix = "Prefix bytes \n\n固定　\n";
    let key = format!("provider_resume:claude-bridge:{sid}");
    let value = json!({"native_ref":"new-native","system_prompt":prefix}).to_string();
    f.service
        .store
        .write_with(move |tx, _| {
            tx.execute("INSERT INTO meta(key,value_json) VALUES (?1,?2)", (key, value))?;
            Ok(())
        })
        .unwrap();
    let mut service = f.service.clone();
    for n in 1..=3 {
        if n == 3 {
            bridge.close_session(&sid);
            service = f.restart();
        }
        service
            .turn_send(
                &f.admin,
                command(
                    &format!("prefix-resume-{n}"),
                    json!({"session_id":sid,"skip_prefetch":true,
            "content":[{"type":"text","text":format!("prefix resume {n}")}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while f.events(&sid, "run.finished").len() < n {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.events(&sid, "run.finished").last().unwrap()["status"], "succeeded");
        let finalized = f.events(&sid, "message.finalized");
        let text = finalized.iter().rev().find(|m| m["role"] == "assistant").unwrap()["text"].as_str().unwrap();
        let observed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(observed, json!({"native":"new-native","initPrefix":prefix,"turnPrefix":prefix}));
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_then_stop_then_restart_resumes_first_turn_at_sealed_anchor() {
    rewind_then_stop_and_restart(false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_then_stop_then_missing_anchor_recovers_with_durable_reason() {
    rewind_then_stop_and_restart(true).await;
}

async fn rewind_then_stop_and_restart(missing_after_stop: bool) {
    let f = w11_review_tests::Fixture::new();
    let script = f._dir.path().join("fake-claude.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';
let n=0;let native='fake-'+process.pid;const history=[];const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',line=>{
const r=JSON.parse(line),p=r.params??{};
if(r.op==='initialize'){native=p.session_id??native;emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',warnings:[]}}});return;}
emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
if(r.op==='send_turn'||r.op==='rewind'){
 if(p.prompt.split('[Current request]').pop().includes('HANG_W16D'))return;
 const rewindOk=r.op==='rewind'&&p.resume_session_at==='anchor-1'&&p.session_id===native&&Boolean(p.transcript_path);
 if(rewindOk)history.push('seed context');
 history.push(p.prompt);const anchor='anchor-'+(++n);emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid:anchor,message:{content:[{type:'text',text:history.some(x=>x.includes('seed context'))?'CONTEXT_OK':'LOST_CONTEXT'}]}}});
 emit({type:'event',event:'turn_completed',data:{session_id:native,safe_rewind_anchor:anchor,is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
}
});
"#).unwrap();
    let profile = f._dir.path().join("claude-profile");
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        claude_config_dir: Some(profile.clone()),
        rpc_timeout: Duration::from_millis(100),
        shutdown_timeout: Duration::from_millis(10),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "seed-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed context"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    f.service.turn_send(&f.admin,w11_review_tests::command("extra-before-real-revert",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"discard this extra turn"}]}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let native = bridge.claude_session_id(&sid).unwrap();
    let cwd = f.service.sessions.lock().unwrap()[&sid].workspace_root.clone();
    let transcript =
        harness_providers::claude_bridge::resolve_claude_transcript_path(&native, &cwd, Some(&profile)).unwrap();
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let write_anchor = |anchor| {
        std::fs::write(&transcript, format!("{}\n", json!({"type":"assistant","uuid":anchor,"sessionId":native,"message":{"content":[{"type":"text","text":"seed context"}]}}))).unwrap()
    };
    write_anchor("different-anchor");
    let revert = |id| {
        w11_review_tests::command(
            id,
            json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":"context_only"}),
        )
    };
    let before = f.seq(&sid);
    let error = f.service.session_context_mutate(&f.admin, "session.revert", revert("missing-w16d")).await.unwrap_err();
    assert_eq!(error.message, "UNSAFE_REWIND_ANCHOR");
    assert_eq!(f.seq(&sid), before);
    write_anchor("anchor-1");
    f.service.session_context_mutate(&f.admin, "session.revert", revert("rewind-w16d")).await.unwrap();
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "hang-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"HANG_W16D"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while bridge.active_turn_run_id(&sid).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let run = bridge.active_turn_run_id(&sid).unwrap();
    f.service
        .turn_interrupt(
            &f.admin,
            w11_review_tests::command("stop-w16d", json!({"session_id":sid,"run_id":run,"reason":"user_stop"})),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // 停止后模拟桥接进程回收，保留未 ACK 的已接受激活 / Reap bridge after stop; retain the unacknowledged accepted activation.
    bridge.close_session(&sid);
    assert!(bridge.claude_session_id(&sid).is_none());
    if missing_after_stop {
        write_anchor("different-anchor");
    }
    assert!(pending_backend_context(&f.service.store, &sid, "claude-bridge").unwrap().is_some());
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "resume-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while f.events(&sid, "run.finished").len() < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished").last().unwrap()["status"], "succeeded");
    let warnings = f.events(&sid, "provider.warning");
    let recovery = warnings.iter().find(|v| v["code"] == "REWIND_RECOVERED");
    if missing_after_stop {
        assert!(recovery.unwrap()["reason"].as_str().unwrap().contains("UUID is not in the current Claude transcript"));
        assert_ne!(bridge.claude_session_id(&sid).as_deref(), Some(native.as_str()));
    } else {
        assert!(recovery.is_none());
        assert_eq!(bridge.claude_session_id(&sid).as_deref(), Some(native.as_str()));
    }
    assert_eq!(
        f.events(&sid, "message.finalized").iter().rev().find(|m| m["role"] == "assistant").unwrap()["text"],
        "CONTEXT_OK"
    );
    assert!(!f
        .events(&sid, "provider.warning")
        .iter()
        .any(|v| v["message"].as_str().is_some_and(|m| m.contains("此前对话历史对该后端不可见"))));
    assert!(pending_backend_context(&f.service.store, &sid, "claude-bridge").unwrap().is_none());
    for index in 0..2 {
        f.service.turn_send(&f.admin,w11_review_tests::command(&format!("after-recovery-{index}"),json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"follow-up without repeating context"}]}))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while f.events(&sid, "run.finished").len() < 4 + index {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            f.events(&sid, "message.finalized").iter().rev().find(|m| m["role"] == "assistant").unwrap()["text"],
            "CONTEXT_OK"
        );
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}
// Uses only fixture keys in an isolated config-path namespace, never real credentials.
#[cfg(windows)]
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_direct_key_is_write_only_persistent_replaceable_and_deleted() {
    use axum::{routing::get, Json, Router};
    use harness_providers::chatgpt::keyring::ProviderKeySlot;
    let f = w11_review_tests::Fixture::new();
    let path = f._dir.path().join("provider-fixture.json");
    let registry = &f.service.registry;
    registry.configure_catalog(path.clone(), vec![]);
    let slot = ProviderKeySlot::new(&path, "fixture").unwrap();
    assert!(slot.load().unwrap().is_none());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(
        "/v1/models",
        get(|headers: axum::http::HeaderMap| async move {
            let name = match headers["authorization"].to_str().unwrap() {
                "Bearer sk-fixture-first" => "first",
                "Bearer sk-fixture-second" => "second",
                _ => panic!("unexpected credential"),
            };
            Json(json!({"data":[{"id":name},{"id":"sk-fixture-first".replace("first", name)}]}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let save = |key: &str, env: &str| {
        json!({"provider":{
            "id":"fixture","kind":"responses","base_url":url,"api_key":key,"api_key_env":env
        }})
    };
    for (key, expected) in [("sk-fixture-first", "first"), ("", "first"), ("sk-fixture-second", "second")] {
        let state = f.service.provider_save(&f.admin, save(key, "")).await.unwrap();
        assert_eq!(state["key_source"], "direct");
        assert_eq!(state["key_set"], true);
        assert!(!state.to_string().contains("sk-fixture-"));
        assert_eq!(state["models"], json!([expected]));
        assert!(!registry.catalog_list().to_string().contains("sk-fixture-"));
        let config = std::fs::read_to_string(&path).unwrap();
        assert!(!config.contains("sk-fixture-"));
        let value: Value = serde_json::from_str(&config).unwrap();
        registry.configure_catalog(path.clone(), serde_json::from_value(value["providers"].clone()).unwrap());
        assert!(registry.get_provider("fixture").unwrap().provider.is_some());
        assert_eq!(registry.check_provider("fixture").await.unwrap()["models"], json!([expected]));
    }
    let state = f.service.provider_save(&f.admin, save("", "HARNESS_UNSET_DIRECT_FIXTURE")).await.unwrap();
    assert_eq!(state["key_source"], "env");
    assert_eq!(state["key_set"], false);
    assert!(slot.load().unwrap().is_none());
    f.service.provider_save(&f.admin, save("sk-fixture-first", "")).await.unwrap();
    f.service.provider_delete(&f.admin, json!({"provider_id":"fixture", "force":true})).await.unwrap();
    assert!(slot.load().unwrap().is_none());
    server.abort();
}

// Manage authorization and environment references remain unchanged.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_save_requires_manage_preserves_config_and_checks_immediately() {
    let clock = Arc::new(harness_types::ManualClock::new(1_000));
    let f = w11_review_tests::Fixture::with_clock(clock.clone());
    let path = f._dir.path().join("config.json");
    std::fs::write(&path, r#"{"schema_version":16,"lan":{"enabled":true,"addresses":["10.0.0.2"]},"extra":"keep"}"#)
        .unwrap();
    f.service.registry.configure_catalog(path.clone(), vec![]);
    let params = json!({"provider":{"id":"fixture","kind":"chat_completions","base_url":"http://127.0.0.1:1/v1","api_key_env":"HARNESS_KEY_W16D_UNSET","models":["fixture-flash"]}});
    let mut guest = f.admin.clone();
    guest.scopes = vec![harness_types::DeviceScope::Read];
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(f.service.provider_save(&guest, params.clone()).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    clock.advance_ms(250);
    let state = f.service.provider_save(&f.admin, params).await.unwrap();
    assert_eq!(state["available"], false);
    assert!(state["reason"].as_str().unwrap().contains("HARNESS_KEY_W16D_UNSET"));
    assert_eq!(state["checked_at_ms"], 1_250);
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["extra"], "keep");
    assert_eq!(saved["lan"]["addresses"][0], "10.0.0.2");
    assert_eq!(saved["providers"][0]["api_key_env"], "HARNESS_KEY_W16D_UNSET");
    assert!(saved["providers"][0].get("api_key").is_none());
}

// /models 成功不证明可对话；401 置灰，显式检测仅清回待验证，不发对话探测。
// Successful model discovery is not chat authorization; 401 disables selection, recheck returns to unverified without chat probes.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_auth_failure_disables_provider_and_recheck_only_fetches_models() {
    use std::io::{Read, Write};
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut s, _) = listener.accept().unwrap();
            let mut b = [0; 8192];
            let n = s.read(&mut b).unwrap();
            assert!(String::from_utf8_lossy(&b[..n]).starts_with("GET /v1/models "));
            let body = r#"{"data":[{"id":"flash"}]}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                .unwrap();
        }
    });
    let p = harness_providers::catalog::ProviderConfig {
        id: "command".into(),
        kind: "chat_completions".into(),
        base_url: format!("http://{addr}/v1"),
        api_key_env: "PATH".into(),
        models: vec![],
        ..Default::default()
    };
    f.service.registry.configure_catalog(f._dir.path().join("catalog.json"), vec![p]);
    let checked = f.service.registry.check_provider("command").await.unwrap();
    assert_eq!(checked["connectivity"], "reachable");
    assert_eq!(checked["conversation_status"], "unverified");
    let fingerprint = f.service.registry.catalog.fingerprint("command");
    f.service.registry.catalog.observe(
        "command",
        &fingerprint,
        &Err(ProviderError::AuthRequired { message: "HTTP 401: expired key".into() }),
        Some(&f.service.store),
        &f.service.dispatcher,
        &sid,
    );
    let disabled = f.service.registry.catalog_list()["items"][0].clone();
    assert_eq!(disabled["available"], false);
    assert_eq!(disabled["conversation_status"], "auth_invalid");
    assert!(disabled["reason"].as_str().unwrap().contains("command"));
    assert!(disabled["reason"].as_str().unwrap().contains("重新检测"));
    assert!(f.events(&sid, "provider.warning").iter().any(|v| v["code"] == "PROVIDER_AUTH_INVALID"));
    let restored = f.service.registry.recheck_provider("command").await.unwrap();
    assert_eq!(restored["available"], true);
    assert_eq!(restored["connectivity"], "reachable");
    assert_eq!(restored["conversation_status"], "unverified");
    worker.join().unwrap();
}
// AGY 和 Claude 靠账号登录，没有密钥：一次登录失效不能写成“密钥过期”，也不能把整个供应商一直停用。
// AGY and Claude sign in with an account: one failed sign-in is not an expired key and must not disable the provider for good.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_out_account_is_reported_as_such_and_does_not_disable_its_provider() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let login = |id: &str, kind: &str| harness_providers::catalog::ProviderConfig {
        id: id.into(),
        kind: kind.into(),
        ..Default::default()
    };
    f.service.registry.configure_catalog(
        f._dir.path().join("catalog.json"),
        vec![login("agy", "agy"), login("claude-bridge", "claude-bridge")],
    );
    let catalog = &f.service.registry.catalog;
    for id in ["agy", "claude-bridge"] {
        let ready = json!({"provider_id": id, "available": true, "conversation_status": "ready"});
        catalog.set_test_state(id, ready.clone());
        catalog.observe(
            id,
            &catalog.fingerprint(id),
            &Err(ProviderError::AuthRequired { message: "please sign in again".into() }),
            Some(&f.service.store),
            &f.service.dispatcher,
            &sid,
        );
        assert_eq!(catalog.state_of(id), Some(ready), "{id}");
        let warnings = f.events(&sid, "provider.warning");
        let warning = warnings.iter().find(|v| v["provider_id"] == id).expect("a warning");
        assert_eq!(warning["code"], "PROVIDER_AUTH_INVALID");
        let message = warning["message"].as_str().unwrap();
        assert!(message.contains("please sign in again") && !message.contains("密钥"), "{message}");
    }
    let stuck: i64 = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT COUNT(*) FROM meta WHERE key LIKE 'provider_auth:%'", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(stuck, 0, "nothing is left behind that a new sign-in would not clear");
}
// 原生 HTTP 401 必须经实际发送路径反馈，不仅是状态辅助函数 / Exercise auth feedback through a real native HTTP request.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_http_401_preserves_input_and_marks_provider_auth_invalid() {
    use std::io::{Read, Write};
    let f = w11_review_tests::Fixture::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done, done_rx) = oneshot::channel();
    let worker = std::thread::spawn(move || {
        for step in 0..2 {
            let (mut s, _) = listener.accept().unwrap();
            let mut b = [0; 32768];
            let n = s.read(&mut b).unwrap();
            let request = String::from_utf8_lossy(&b[..n]);
            let (status, body) = if step == 0 {
                assert!(request.starts_with("GET /v1/models "));
                ("200 OK", r#"{"data":[{"id":"one"}]}"#)
            } else {
                assert!(request.starts_with("POST /v1/chat/completions "));
                ("401 Unauthorized", r#"{"error":{"message":"API key expired"}}"#)
            };
            write!(s, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                .unwrap();
        }
        let _ = done.send(());
    });
    let provider = harness_providers::catalog::ProviderConfig {
        id: "test".into(),
        kind: "chat_completions".into(),
        base_url: format!("http://{addr}/v1"),
        api_key_env: "PATH".into(),
        models: vec!["one".into()],
        ..Default::default()
    };
    f.service.registry.configure_catalog(f._dir.path().join("catalog.json"), vec![provider]);
    f.service.registry.check_provider("test").await.unwrap();
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "auth-401-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"preserve my message"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    if let Err(error) = tokio::time::timeout(Duration::from_secs(5), done_rx).await {
        let recent = f.service.store.list_events(&sid, 0, 1000).unwrap();
        let statuses: Vec<_> = recent
            .iter()
            .filter(|e| e.event_type.contains("error") || e.event_type.contains("finished"))
            .map(|e| (&e.event_type, &e.payload_json))
            .collect();
        panic!("native HTTP request did not finish: {error}; statuses={statuses:?}");
    }
    worker.join().unwrap();
    assert_eq!(f.events(&sid, "run.finished").last().unwrap()["status"], "failed");
    assert_eq!(f.events(&sid, "input.enqueued")[0]["text"], "preserve my message");
    let state = f.service.registry.catalog_list()["items"][0].clone();
    assert_eq!(state["available"], false);
    assert_eq!(state["conversation_status"], "auth_invalid");
    assert!(state["last_error"].as_str().unwrap().contains("expired"));
}
// 接受与定稿共用一条用户消息；幂等重试也不能再创建一条。
// Acceptance and finalization share one user message, including idempotent retries.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_successful_turn_has_one_canonical_user_message_even_after_retry() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let params = w11_review_tests::command(
        "r2-one-input",
        json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"one canonical message"}]}),
    );
    let first = f.service.turn_send(&f.admin, params.clone()).await.unwrap();
    f.finalized(&sid).await;
    assert_eq!(f.service.turn_send(&f.admin, params).await.unwrap(), first);
    let inputs = f.events(&sid, "input.enqueued");
    assert_eq!(inputs.len(), 1);
    let users: Vec<_> = f.events(&sid, "message.finalized").into_iter().filter(|e| e["role"] == "user").collect();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0]["message_id"], inputs[0]["message_id"]);
    let count: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 1);
    let replay = f.restart();
    let timeline = replay.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert_eq!(timeline["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count(), 1);
}

// 配对设备确实没有 exec；仅文件/双回退拒绝不是供应商问题，不能放宽安全边界。
// Paired phone scopes lack exec; file revert denial is real authorization, not provider health.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_file_revert_requires_exec_but_context_revert_does_not() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "r2-revert-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let mut paired = f.admin.clone();
    paired.scopes =
        vec![harness_types::DeviceScope::Read, harness_types::DeviceScope::Send, harness_types::DeviceScope::Approve];
    let cp = f.service.session_get(json!({"session_id":sid})).unwrap()["active_checkpoint_id"].clone();
    for mode in ["files_only", "both"] {
        let error = f
            .service
            .session_context_mutate(
                &paired,
                "session.revert",
                w11_review_tests::command(
                    mode,
                    json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":mode}),
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(error.message, "FORBIDDEN");
    }
    f.service
        .session_context_mutate(
            &paired,
            "session.revert",
            w11_review_tests::command(
                "r2-context",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":"context_only"}),
            ),
        )
        .await
        .unwrap();
}

#[test]
fn permission_preview_shows_the_real_change_and_says_when_it_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path();
    let before = "one\ntwo\nthree\n";
    std::fs::write(ws.join("a.txt"), before).unwrap();
    let rev = harness_tools::files::compute_blake3(before.as_bytes()).1;
    let shown = |tool: &str, input: Value| tool_permission_preview(ws, tool, &input).as_str().unwrap().to_owned();
    // 版本过期时算不出差异，也要看得到模型想改什么 / A stale edit still shows what was asked for.
    for rev in [rev.as_str(), "deadbeef"] {
        let diff = shown(
            "h.edit",
            json!({"path":"a.txt","expected_rev":rev,"edits":[{"start":2,"end":2,"old_anchor":"two","new_text":"TWO"}]}),
        );
        assert!(diff.contains("-two\n+TWO"), "{diff}");
    }
    let diff = shown("write", json!({"path":"a.txt","content":"one\nthree\n"}));
    assert!(diff.contains("-two\n") && !diff.contains("+one"), "{diff}");
    assert!(shown("daemon_stop", json!({"id":"dev-server"})).contains("dev-server"));
    assert!(
        shown("bash", json!({"cmd":"x".repeat(20_000)})).ends_with("（预览已截断：共 20000 字，只显示前 12000 字）")
    );
    assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), before);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_permission_request_includes_file_path_and_bounded_preview() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let details =
        tool_permission_preview(Path::new("."), "write", &json!({"path":"preview.txt","content":"hello preview"}));
    let (id, _rx, _deadline) = f
        .service
        .permissions
        .request_permission_details(&sid, "r2-call", "write", json!(["preview.txt"]), details)
        .unwrap();
    let event = &f.events(&sid, "permission.requested")[0];
    assert_eq!(event["resources"][0], "preview.txt");
    assert_eq!(event["preview"], "hello preview");
    f.service.permissions.reply(&f.admin, &id, PermissionDecisionKind::Once).unwrap();
    assert_eq!(f.events(&sid, "permission.resolved").len(), 1);
}
// 第一次停止必须取消匹配的活动回合，且保留已输出部分。
// The first stop cancels the matching active run and retains already emitted text.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_first_stop_cancels_streaming_turn_and_retains_partial_text() {
    use super::w11_review_tests::{command, Fixture};
    let raw = r#"partial output <note kind="progress" status="active">keep this note</note>"#;
    for partial in [Some(raw), None] {
        let f = Fixture::new();
        let sid = f.create();
        *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
        let first = match partial {
            Some(text) => ModelEvent::TextDelta { text: text.into() },
            None => ModelEvent::ContextSnapshot { input_tokens: 42 },
        };
        f.model.scripts.lock().unwrap().push_back(vec![first]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    "r2-stop-send",
                    json!({
                        "session_id": sid, "skip_prefetch": true,
                        "content": [{"type": "text", "text": "long turn"}],
                    }),
                ),
            )
            .await
            .unwrap();
        let run = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let ready = if partial.is_some() {
                    !f.service.dispatcher.live_message_ids(&sid).is_empty()
                } else {
                    f.events(&sid, "context.usage").iter().any(|e| e["context_tokens"] == 42)
                };
                if ready {
                    break f.events(&sid, "run.started")[0]["run_id"].as_str().unwrap().to_owned();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let response = f
            .service
            .turn_interrupt(
                &f.admin,
                command(
                    "r2-first-stop",
                    json!({
                        "session_id": sid, "run_id": run, "reason": "user_stop",
                    }),
                ),
            )
            .await
            .unwrap();
        assert_eq!(response["status"], "requested");
        let finalized = f.finalized(&sid).await;
        let msg_id = format!("msg_{run}");
        let expected =
            if partial.is_some() { "partial output" } else { "（上一回合已被取消，未完成。）" };
        assert_eq!(finalized["message_id"], msg_id);
        assert_eq!(finalized["text"].as_str().unwrap().trim(), expected);
        assert_eq!(finalized["complete"], false);
        assert_eq!(f.events(&sid, "message.finalized").iter().filter(|e| e["role"] == "assistant").count(), 1);
        assert_eq!(f.events(&sid, "message.part").len(), usize::from(partial.is_some()));
        let notes = f.events(&sid, "note.recorded");
        assert_eq!(notes.len(), usize::from(partial.is_some()));
        if partial.is_some() {
            assert_eq!(notes[0]["content"], "keep this note");
            assert_eq!(finalized["extracted_notes"][0], notes[0]["note_id"]);
        }
        let finished = f.events(&sid, "run.finished");
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0]["status"], "cancelled");
        assert!(f.service.dispatcher.live_message_ids(&sid).is_empty());
        let online = f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
        let restarted = f.restart().ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
        assert_eq!(online.window_messages, restarted.window_messages);
        assert_eq!(online.last_canonical_input_usage, restarted.last_canonical_input_usage);
        if partial.is_none() {
            assert_eq!(online.effective_window_tokens, 42);
        }
        assert_eq!(online.window_messages.iter().map(|m| m.role).collect::<Vec<_>>(), [Role::User, Role::Assistant]);
        assert_eq!(online.window_messages[1].id.as_str(), msg_id);
        assert_eq!(online.window_messages[1].blocks, vec![Block::Text { text: partial.unwrap_or(expected).into() }]);
    }
}

// 相同文本不是幂等键；并发工具及进程重启共享同一持久会话。
// Identical text is not an idempotency key; concurrent tools and restarted processes share one session.
#[test]
fn r2_repeated_input_concurrent_write_child() {
    let Ok(root) = std::env::var("HARNESS_R2_COMBINED_ROOT") else {
        return;
    };
    let root = PathBuf::from(root);
    let store = Store::open(harness_store::StoreConfig::new(root.join("data"))).unwrap();
    let sid = std::env::var("HARNESS_R2_COMBINED_SID").unwrap();
    let round = std::env::var("HARNESS_R2_COMBINED_ROUND").unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(4));
    let workers: Vec<_> = (0..4)
        .map(|index| {
            let (store, root, sid, round, barrier) =
                (store.clone(), root.clone(), sid.clone(), round.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut gateway = ToolGateway::new(root.join("workspace"), store, HarnessFeatures::vanilla_classic());
                gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(sid));
                barrier.wait();
                let path = format!("round-{round}-write-{index}.txt");
                gateway
                    .write(&path, "concurrent write", harness_tools::WriteOptions::default())
                    .expect("concurrent write must persist without constraint conflicts");
                assert_eq!(std::fs::read_to_string(root.join("workspace").join(path)).unwrap(), "concurrent write");
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_repeated_text_distinct_commands_with_concurrent_writes_persist_once() {
    const SENDS: usize = 4;
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    std::fs::create_dir(f._dir.path().join("workspace")).unwrap();
    // Hold the first turn open until both fresh tool processes have finished: tool writes
    // necessarily occur while this session has an accepted, unfinished user turn.
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "pending tools".into() }]);
    let send = |index| {
        w11_review_tests::command(
            &format!("r2-identical-{index}"),
            json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"same repeated input"}]}),
        )
    };
    f.service.turn_send(&f.admin, send(0)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(&sid, "run.started").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let root = f._dir.path().to_owned();
    let child_sid = sid.clone();
    let writes = tokio::task::spawn_blocking(move || {
        (0..2)
            .map(|round| {
                let output = harness_process::command(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "runtime_bridge::w16d_tests::r2_repeated_input_concurrent_write_child",
                        "--nocapture",
                    ])
                    .env("HARNESS_R2_COMBINED_ROOT", &root)
                    .env("HARNESS_R2_COMBINED_SID", &child_sid)
                    .env("HARNESS_R2_COMBINED_ROUND", round.to_string())
                    .output()
                    .unwrap();
                (
                    output.status.success(),
                    format!(
                        "round {round}: {}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    ),
                )
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap();
    assert!(f.events(&sid, "run.finished").is_empty(), "writes must overlap the first turn");
    gate.notify_one();
    f.finalized(&sid).await;
    for index in 1..SENDS {
        f.service.turn_send(&f.admin, send(index)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while f.events(&sid, "run.finished").len() < index + 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let inputs = f.events(&sid, "input.enqueued");
    let users: Vec<_> =
        f.events(&sid, "message.finalized").into_iter().filter(|event| event["role"] == "user").collect();
    let (user_rows, event_rows, distinct_event_ids, file_rows): (i64, i64, i64, i64) = f.service.store.read_with(|c| {
        Ok((
            c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?,
            c.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?,
            c.query_row("SELECT COUNT(DISTINCT event_id) FROM event", [], |r| r.get(0))?,
            c.query_row("SELECT COUNT(*) FROM file_change fc JOIN event e ON e.gseq=fc.completed_gseq WHERE e.stream_id=?1 AND fc.phase='applied'", [&sid], |r| r.get(0))?,
        ))
    }).unwrap();
    // Aggregate failures so the negative control exposes both independent P0 regressions.
    let mut failures = Vec::new();
    if user_rows != SENDS as i64 {
        failures.push(format!("expected {SENDS} user rows, got {user_rows}"));
    }
    for (ok, diagnostic) in &writes {
        if !ok {
            failures.push(diagnostic.clone());
        }
    }
    if file_rows != 8 {
        failures.push(format!("expected 8 applied file changes, got {file_rows}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(inputs.len(), SENDS);
    assert_eq!(users.len(), SENDS);
    let accepted_ids: BTreeSet<_> = inputs.iter().map(|e| e["message_id"].as_str().unwrap()).collect();
    assert_eq!(accepted_ids.len(), SENDS, "distinct commands must not dedupe identical text");
    for (input, user) in inputs.iter().zip(&users) {
        assert_eq!(input["text"], "same repeated input");
        assert_eq!(input["message_id"], user["message_id"]);
        let rows: i64 = f
            .service
            .store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM message WHERE session_id=?1 AND id=?2 AND role='user'",
                    (&sid, input["message_id"].as_str().unwrap()),
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(rows, 1, "each accepted send must have exactly one durable user row");
    }
    assert_eq!(event_rows, distinct_event_ids);
    assert_eq!(f.events(&sid, "run.finished").len(), SENDS);
    assert!(f.events(&sid, "run.finished").iter().all(|e| e["status"] == "succeeded"));
    assert_eq!(f.events(&sid, "file.change").iter().filter(|e| e["phase"] == "applied").count(), 8);
    let replay = f.restart().session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert_eq!(replay["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "user").count(), SENDS);
}

// The durable idempotency key is (device_id, command_id), never message text.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn r2_same_message_idempotency_key_concurrently_persists_one_row() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let params = w11_review_tests::command(
        "r2-same-key",
        json!({
            "session_id": sid, "skip_prefetch": true,
            "content": [{"type": "text", "text": "one accepted input"}]
        }),
    );
    let (first, second) =
        tokio::join!(f.service.turn_send(&f.admin, params.clone()), f.service.turn_send(&f.admin, params.clone()),);
    let first = first.unwrap();
    assert_eq!(second.unwrap(), first);
    f.finalized(&sid).await;
    let restarted = f.restart();
    assert_eq!(restarted.turn_send(&f.admin, params).await.unwrap(), first);
    assert_eq!(f.events(&sid, "input.enqueued").len(), 1);
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    let enqueued = &f.events(&sid, "input.enqueued")[0];
    assert_eq!(enqueued["command_id"], "r2-same-key");
    assert_eq!(enqueued["device_id"], f.admin.id);
    let accepted = enqueued["message_id"].clone();
    let (rows, dedupe): (i64, i64) = f
        .service
        .store
        .read_with(|c| {
            Ok((
                c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| r.get(0))?,
                c.query_row("SELECT COUNT(*) FROM command_dedupe WHERE command_id='r2-same-key'", [], |r| r.get(0))?,
            ))
        })
        .unwrap();
    assert_eq!((rows, dedupe), (1, 1));
    let finalized: Vec<_> = f.events(&sid, "message.finalized").into_iter().filter(|e| e["role"] == "user").collect();
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0]["message_id"], accepted);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_user_message_upsert_by_canonical_id_is_idempotent() {
    use harness_runtime::{persist_turn_commit, StoreTurnCommitRequest, TowerStateSnapshot};
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let message = Message {
        id: harness_types::MessageId::new("accepted-canonical-id"),
        seq: 0,
        role: Role::User,
        blocks: vec![Block::Text { text: "same accepted message".into() }],
        extracted_notes: vec![],
        skeletal_summary: "same accepted message".into(),
        canonical_bytes_ref: None,
        source: Provenance::User { device_id: DeviceId::new(&f.admin.id) },
        is_pinned: false,
        complete: true,
        native_items: vec![],
    };
    let mut finalized_seq = 0;
    for attempt in 0..2 {
        let mut request = StoreTurnCommitRequest {
            session_id: SessionId::new(&sid),
            run_id: RunId::new("same-accepted-run"),
            messages: vec![message.clone()],
            prior_window_messages: vec![],
            extracted_notes: vec![],
            checkpoint_id: harness_types::CheckpointId::new(format!("retry-checkpoint-{attempt}")),
            is_tx_start: false,
            has_applied_writes: false,
            preflight_status: None,
            mark_tx_start_checkpoint_id: None,
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
            tower_state: TowerStateSnapshot::default(),
            context_hash: String::new(),
            at_ms: auth::now_ms(),
        };
        persist_turn_commit(&f.service.store, &mut request).unwrap();
        let (count, seq): (i64, i64) = f
            .service
            .store
            .read_with(|c| {
                Ok((
                    c.query_row("SELECT COUNT(*) FROM message WHERE session_id=?1 AND role='user'", [&sid], |r| {
                        r.get(0)
                    })?,
                    c.query_row("SELECT finalized_seq FROM message WHERE id='accepted-canonical-id'", [], |r| {
                        r.get(0)
                    })?,
                ))
            })
            .unwrap();
        assert_eq!(count, 1, "repeated writes of the same canonical key must keep one row");
        assert!(seq > finalized_seq, "finalization must update, not silently ignore the canonical row");
        finalized_seq = seq;
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_paired_single_user_device_can_revert_files_and_both() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let now = auth::now_ms();
    let (code, _) = auth::Auth::new(f.service.store.clone())
        .create_pair_short(
            &f.admin,
            vec![
                harness_types::DeviceScope::Read,
                harness_types::DeviceScope::Send,
                harness_types::DeviceScope::Approve,
                harness_types::DeviceScope::Exec,
            ],
            120,
            now,
        )
        .unwrap();
    let auth = auth::Auth::new(f.service.store.clone());
    let (_, token) = auth.consume(&code, "own phone", "web", false, now).unwrap();
    let phone = auth.by_token(&token, now).unwrap();
    assert!(phone.scopes.contains(&harness_types::DeviceScope::Exec));
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "exec-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let cp = f.service.session_get(json!({"session_id":sid})).unwrap()["active_checkpoint_id"].clone();
    for mode in ["files_only", "both"] {
        let root = f.service.resolve_workspace_path("isolated").unwrap();
        let mut gateway = ToolGateway::new(&root, f.service.store.clone(), HarnessFeatures::vanilla_classic());
        gateway.attach_session(WorkspaceId::new("isolated"), SessionId::new(&sid));
        gateway.write("paired-revert.txt", "own file", harness_tools::WriteOptions::default()).unwrap();
        assert!(root.join("paired-revert.txt").exists());
        f.service
            .session_context_mutate(
                &phone,
                "session.revert",
                w11_review_tests::command(
                    mode,
                    json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":mode}),
                ),
            )
            .await
            .unwrap();
        assert!(!root.join("paired-revert.txt").exists());
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn e_fable_dropdown_id_survives_session_storage_and_sdk_wire_without_alias() {
    let f = w11_review_tests::Fixture::new();
    let script = f._dir.path().join("fake-fable.mjs");
    std::fs::write(&script,r#"
import fs from 'node:fs';import readline from 'node:readline';
const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',line=>{const r=JSON.parse(line),p=r.params??{};
if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},rewind_available:true,preferred_transport:'sdk',warnings:[]}}});return;}
emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
if(r.op==='send_turn'){fs.appendFileSync(new URL('./model-wire.jsonl',import.meta.url),JSON.stringify({model:p.model})+'\n');emit({type:'event',event:'stream_message',data:{type:'assistant',message:{id:'fake-fable-response',model:'claude-fable-5-2',content:[{type:'text',text:'fixture only'}]}}});emit({type:'event',event:'turn_completed',data:{session_id:'fake',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});}
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    bridge.startup_self_check().await;
    f.service.registry.set_claude_bridge(bridge.clone());
    let (models, _) = harness_providers::catalog::merge_claude_models(vec!["claude-fable-5-1".into()]);
    let selected = models.iter().find(|m| m.as_str() == "claude-fable-5-2").unwrap();
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: models.clone(),
        has_key: true,
        provider: None,
    });
    let sid=f.service.session_create(&f.admin,w11_review_tests::command("fable-session",json!({"workspace_id":"isolated","baseline_tier":"low","explicit_model":format!("test/{selected}"),"thinking":"low"}))).unwrap()["session_id"].as_str().unwrap().to_owned();
    let stored: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT model_id FROM session WHERE id=?1", [&sid], |r| r.get(0))?))
        .unwrap();
    assert_eq!(stored, *selected);
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "fable-fixture",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"no real model call"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let wire: Value =
        serde_json::from_str(std::fs::read_to_string(f._dir.path().join("model-wire.jsonl")).unwrap().trim()).unwrap();
    assert_eq!(wire["model"], *selected);
    let assistant = f.events(&sid, "message.finalized").into_iter().find(|e| e["role"] == "assistant").unwrap();
    assert_eq!(assistant["actual_model"], *selected);
    bridge.shutdown(Duration::from_secs(2)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn e_usage_ttl_reads_persisted_last_request_and_actual_model_survives_reload() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    assert!(f.service.usage_get(json!({"session_id":sid})).unwrap()["cache_ttl_remaining_ms"].is_null());
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "done".into() },
        ModelEvent::NativeItemCaptured {
            item: harness_types::NativeItem {
                backend: "fixture".into(),
                kind: "actual_model".into(),
                payload: json!({"model":"actual-fixture-version"}),
            },
        },
    ]);
    f.service.turn_send(&f.admin,w11_review_tests::command("cache-and-model",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"cache and actual model"}]}))).await.unwrap();
    f.finalized(&sid).await;
    let replay = f.restart();
    let timeline = replay.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    let assistant = timeline["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["actual_model"], "actual-fixture-version");
    let ttl = replay.usage_get(json!({"session_id":sid})).unwrap()["cache_ttl_remaining_ms"].as_i64().unwrap();
    assert!(ttl > 0 && ttl <= 300_000);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn e_reasoning_delta_reaches_live_web_snapshot_before_finalization() {
    let f = w11_review_tests::Fixture::new();
    let sid = f.create();
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ReasoningDelta { text: "visible thinking".into() }]);
    f.service
        .turn_send(
            &f.admin,
            w11_review_tests::command(
                "thinking-live",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"think"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.service.dispatcher.live_message_ids(&sid).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let replay = f
        .service
        .dispatcher
        .begin(
            &f.admin,
            crate::replay::Subscribe {
                session_ids: vec![sid.clone()],
                include_global: false,
                mode: "baseline".into(),
                cursor: None,
            },
        )
        .unwrap();
    let blocks: Vec<_> =
        replay.notifications.iter().flat_map(|n| n["params"]["live_blocks"].as_array().into_iter().flatten()).collect();
    assert!(blocks.iter().any(|b| b["reasoning"] == "visible thinking" && b["text"] == ""));
    assert!(f.events(&sid, "run.finished").is_empty());
    gate.notify_one();
    f.finalized(&sid).await;
    assert!(f
        .events(&sid, "message.finalized")
        .iter()
        .any(|m| m["role"] == "assistant" && m["reasoning"] == "visible thinking"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_finished_turn_wakes_once_in_a_fresh_native_window() {
    use super::w11_review_tests::{command, Fixture};
    use crate::agy_mcp::window::AUTO_WAKE_KIND;
    let f = Fixture::new();
    let script = f._dir.path().join("auto-handoff-fixture.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
let round = 0;
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const config = p.context_handoff;
  const env = p.mcp_servers.harness.env;
  const headers = {'content-type':'application/json','x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
'x-harness-window-nonce':config.nonce,'x-harness-mcp-catalog':config.catalog_id};
  const post = async (url, data) => {
const res = await fetch(url, {method:'POST',headers,body:JSON.stringify(data)});
const reply = await res.json();
assert.ok(res.ok, JSON.stringify(reply));
return reply;
  };
  const control = (op, rest) => post(config.endpoint, {op,...rest});
  await control('enabled');
  let native = 'old-native', text = '可以在这里换窗';
  if (++round === 1) {
assert.equal(config.after_turn, false);
await control('observe', {native,request:'request-in-old-window',tokens:180000});
const ledger = await post(env.HARNESS_MCP_ENDPOINT, {tool:'ledger_append',arguments:{
  task_id:'task',title:'Implement handoff',status:'in_progress',text:'Implementation complete',next_step:'Run HANDOFF_ONLY_TESTS'}});
assert.equal(ledger.is_error,false,JSON.stringify(ledger));
  } else {
assert.equal(round, 2);
assert.equal(config.after_turn, true);
const plan = await control('prepare_auto');
assert.equal(plan.switch, true, JSON.stringify(plan));
assert.equal(plan.old, native);
assert.match(plan.prompt, /已换窗.*只做.*next_step.*不要重做/s);
assert.match(plan.prompt, /Run HANDOFF_ONLY_TESTS/);
const previous_session_id = native;
native = 'new-native';
const first_sdk_request = { text_utf8_bytes: Buffer.byteLength(plan.prompt), image_count: 0,
  ignored: 'not persisted' };
assert.equal((await control('commit', {native,token:plan.token,system_prompt:p.system_prompt,first_sdk_request})).committed, true);
assert.equal((await control('commit', {native,token:plan.token,first_sdk_request: {text_utf8_bytes:0}})).committed, true);
emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id}});
await control('observe', {native,request:'request-in-new-window',tokens:4000});
text = 'Ran HANDOFF_ONLY_TESTS once from the ledger.';
  }
  await control('complete', {normal:true});
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid:'anchor-'+round,message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'stream_message',data:{type:'result',session_id:native,is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.service.session_create(&f.admin, command("auto-handoff-session", json!({
        "workspace_id":"isolated", "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service.turn_send(&f.admin, command("auto-handoff-turn", json!({
        "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Implement handoff and run HANDOFF_ONLY_TESTS."}]
    }))).await.unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let runs = f.events(&sid, "run.finished");
            if runs.len() == 2 || runs.iter().any(|run| run["status"] != "succeeded") {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "runs={:?} reminders={:?} handoff={:?}",
            f.events(&sid, "run.finished"),
            f.events(&sid, "context.bridge_auto_handoff_planned"),
            f.events(&sid, "context.bridge_handoff_failed")
        )
    });
    assert_eq!(finished.len(), 2, "{finished:?}");
    assert!(finished.iter().all(|run| run["status"] == "succeeded"), "{finished:?}");
    let switches = f.events(&sid, "context.bridge_handoff");
    assert_eq!(switches.len(), 1);
    assert_eq!(switches[0]["old_native_session"], "old-native");
    assert_eq!(switches[0]["new_native_session"], "new-native");
    let metrics = switches[0]["first_sdk_request"].as_object().expect("numeric SDK telemetry");
    assert!(metrics.values().all(Value::is_u64));
    assert_eq!(metrics.len(), 10);
    assert_eq!(metrics["switch_mode"], 2);
    assert_eq!(metrics["image_count"], 0);
    assert_eq!(metrics["resume_history_bytes"], 0);
    assert_eq!(
        metrics["text_utf8_bytes"].as_u64().unwrap(),
        [
            "intro_bytes",
            "request_bytes",
            "tower_bytes",
            "ledger_bytes",
            "anchors_bytes",
            "actions_bytes",
            "resume_history_bytes",
        ]
        .into_iter()
        .map(|key| metrics[key].as_u64().unwrap())
        .sum::<u64>()
    );
    assert_eq!(f.events(&sid, "context.bridge_auto_handoff_planned").len(), 1);
    assert_eq!(
        f.events(&sid, "input.enqueued").iter().filter(|e| e["notification"]["kind"] == AUTO_WAKE_KIND).count(),
        1
    );
    assert!(f
        .events(&sid, "message.finalized")
        .iter()
        .any(|e| e["text"] == "Ran HANDOFF_ONLY_TESTS once from the ledger."));
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_notification_turn_keeps_the_in_turn_window_controller() {
    use super::w11_review_tests::{command, Fixture};
    use harness_tools::{JobKind, JobState};
    let f = Fixture::new();
    let script = f._dir.path().join("notified-window-fixture.mjs");
    std::fs::write(&script, r#"
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line', line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
    emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
    return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const text = p.context_handoff ? 'window armed' : 'window missing';
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'native',uuid:'anchor',message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'stream_message',data:{type:'result',session_id:'native',is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:'native',is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.service.session_create(&f.admin, command("notified-window-session", json!({
        "workspace_id":"isolated", "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service.ensure_session(&sid).unwrap();
    let jobs = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.gateway.lock().unwrap().jobs().clone();
    let job = jobs.register_job(JobKind::Exec, "notice", CancelToken::default());
    jobs.finish_job(&job, JobState::Succeeded, Some(0), vec![], None);
    tokio::time::timeout(Duration::from_secs(20), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let finalized = f.events(&sid, "message.finalized");
    assert!(finalized.iter().any(|e| e["text"] == "window armed"), "{finalized:?}");
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_explicit_checkpoint_can_rearm_an_authorized_continuation() {
    use super::w11_review_tests::{command, Fixture};
    use crate::agy_mcp::window::AUTO_WAKE_KIND;
    let f = Fixture::new();
    let script = f._dir.path().join("auto-handoff-fixture.mjs");
    std::fs::write(&script, r#"
import assert from 'node:assert/strict';
import readline from 'node:readline';
const emit = x => console.log(JSON.stringify(x));
let round = 0;
readline.createInterface({input:process.stdin}).on('line', async line => {
  const r = JSON.parse(line), p = r.params ?? {};
  if (r.op === 'initialize') {
emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});
return;
  }
  emit({type:'response',id:r.id,ok:true,result:{accepted:true}});
  if (r.op !== 'send_turn') return;
  const config = p.context_handoff;
  const env = p.mcp_servers.harness.env;
  const headers = {'content-type':'application/json','x-harness-mcp-token':env.HARNESS_MCP_TOKEN,
'x-harness-window-nonce':config.nonce,'x-harness-mcp-catalog':config.catalog_id};
  const post = async (url, data) => {
const res = await fetch(url, {method:'POST',headers,body:JSON.stringify(data)});
const reply = await res.json();
assert.ok(res.ok, JSON.stringify(reply));
return reply;
  };
  const control = (op, rest) => post(config.endpoint, {op,...rest});
  await control('enabled');
  const native = 'native-' + (++round);
  assert.equal(config.after_turn, round > 1);
  if (round > 1) {
    const plan = await control('prepare_auto');
    assert.equal(plan.switch, true, JSON.stringify(plan));
    assert.equal(plan.old, 'native-' + (round - 1));
    assert.ok(plan.prompt.includes('Verify phase ' + round));
    await control('commit', {native,token:plan.token,system_prompt:p.system_prompt});
    emit({type:'event',event:'window_handoff',data:{session_id:native,previous_session_id:plan.old}});
    await control('observe',{native,request:'start-'+round,tokens:8000});
  }
  await control('observe',{native,request:'end-'+round,tokens:180000});
  const tool = async (tool, args) => {
    const reply = await post(env.HARNESS_MCP_ENDPOINT,{tool,arguments:args});
    assert.equal(reply.is_error,false,JSON.stringify(reply));
  };
  if (round === 2) await tool('run_code',{code:'return 1;'});
  if (round < 3) await tool('ledger_append',{task_id:'task',title:'Verify project',status:'in_progress',
    text:'Completed phase '+round,next_step:'Verify phase '+(round+1),continue_after_turn:true});
  const text = 'Phase ' + round + ' verified.';
  await control('complete', {normal:true});
  emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:native,uuid:'anchor-'+round,message:{content:[{type:'text',text}]}}});
  emit({type:'event',event:'stream_message',data:{type:'result',session_id:native,is_error:false,result:text}});
  emit({type:'event',event:'turn_completed',data:{session_id:native,is_error:false}});
  emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge = Arc::new(harness_providers::ClaudeBridge::new(ClaudeBridgeConfig {
        bridge_script: Some(script),
        auto_strip_tail_on_idle: false,
        ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.service.session_create(&f.admin, command("auto-handoff-session", json!({
        "workspace_id":"isolated", "features_override":{"enable_claude_in_turn_handoff":true,"enable_skeletal_handoff":true}
    }))).unwrap()["session_id"].as_str().unwrap().to_owned();
    f.service
        .turn_send(
            &f.admin,
            command(
                "auto-handoff-turn",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"Verify all three phases."}]
                }),
            ),
        )
        .await
        .unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let runs = f.events(&sid, "run.finished");
            if runs.len() == 3 || runs.iter().any(|run| run["status"] != "succeeded") {
                break runs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "runs={:?} reminders={:?} handoff={:?}",
            f.events(&sid, "run.finished"),
            f.events(&sid, "context.bridge_auto_handoff_planned"),
            f.events(&sid, "context.bridge_handoff_failed")
        )
    });
    assert_eq!(finished.len(), 3, "{finished:?}");
    assert!(finished.iter().all(|run| run["status"] == "succeeded"), "{finished:?}");
    assert_eq!(f.events(&sid, "context.bridge_handoff").len(), 2);
    assert_eq!(f.events(&sid, "context.bridge_auto_handoff_planned").len(), 2);
    assert_eq!(
        f.events(&sid, "input.enqueued").iter().filter(|e| e["notification"]["kind"] == AUTO_WAKE_KIND).count(),
        2
    );
    assert!(f.events(&sid, "message.finalized").iter().any(|e| e["text"] == "Phase 3 verified."));
    bridge.shutdown(Duration::from_secs(2)).await;
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_daemon_and_background_subagent_do_not_block_window_handoff() {
    use super::w11_review_tests::Fixture;
    use harness_runtime::ToolRunner;
    use harness_tools::{CancelToken, DaemonStartOptions, JobKind, JobState};

    let f = Fixture::new();
    let sid = f.create();
    let _handle = f.service.ensure_session(&sid).unwrap();
    let runner = f.service.sessions.lock().unwrap()[&sid].session_tool_runner.clone();

    // 1. A running session daemon keeps cache keepalive background work active,
    //    but must NOT block Claude window handoff.
    #[cfg(windows)]
    let cmd = "ping -n 30 127.0.0.1 >nul";
    #[cfg(not(windows))]
    let cmd = "sleep 30";
    let status =
        runner.gateway.lock().unwrap().daemon_start("handoff-bg-srv", cmd, DaemonStartOptions::default()).unwrap();
    assert_eq!(status.state, harness_types::events::DaemonState::Running);
    assert!(runner.has_background_work());
    assert!(!runner.blocks_window_handoff());
    assert!(runner.window_handoff_block_reason().is_none());
    let _ = runner.gateway.lock().unwrap().daemon_stop("handoff-bg-srv");
    assert!(!runner.has_background_work());

    // 2. An active background subagent keeps cache keepalive active,
    //    but must NOT block parent window handoff.
    f.service.registry.cache_keepalive.subagents.lock().unwrap().insert(sid.clone(), 1);
    assert!(runner.has_background_work());
    assert!(!runner.blocks_window_handoff());
    assert!(runner.window_handoff_block_reason().is_none());
    f.service.registry.cache_keepalive.subagents.lock().unwrap().remove(&sid);
    assert!(!runner.has_background_work());

    // 3. An unsettled foreground/non-durable job STILL blocks window handoff
    //    and reports the blocking job ID clearly.
    let job_id = runner.jobs.register_foreground_job(JobKind::Exec, "still-running", CancelToken::new());
    assert!(runner.blocks_window_handoff());
    let reason = runner.window_handoff_block_reason().unwrap();
    assert!(reason.contains(job_id.as_str()), "unexpected reason: {reason}");
    runner.jobs.finish_job(&job_id, JobState::Succeeded, Some(0), vec![], None);
    assert!(!runner.blocks_window_handoff());
    assert!(runner.window_handoff_block_reason().is_none());

    f.shutdown().await;
}
