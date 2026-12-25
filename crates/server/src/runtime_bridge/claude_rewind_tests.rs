//! Rewind of a session on the Claude bridge, then a stop and a restart.

use super::test_support::{command, until, Fixture};
use super::*;
use harness_providers::{ClaudeBridge, ClaudeBridgeConfig};

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_then_stop_then_restart_resumes_first_turn_at_sealed_anchor() {
    rewind_then_stop_and_restart(false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn rewind_then_stop_then_missing_anchor_recovers_with_durable_reason() {
    rewind_then_stop_and_restart(true).await;
}

async fn rewind_then_stop_and_restart(missing_after_stop: bool) {
    let f = Fixture::new();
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
        rpc_timeout: Duration::from_secs(10),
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
            command(
                "seed-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed context"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    f.service.turn_send(&f.admin,command("extra-before-real-revert",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"discard this extra turn"}]}))).await.unwrap();
    until("the extra turn to finish", || f.events(&sid, "run.finished").len() >= 2).await;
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
        command(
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
            command(
                "hang-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"HANG_W16D"}]}),
            ),
        )
        .await
        .unwrap();
    until("the turn that hangs to start", || bridge.active_turn_run_id(&sid).is_some()).await;
    let run = bridge.active_turn_run_id(&sid).unwrap();
    f.service
        .turn_interrupt(&f.admin, command("stop-w16d", json!({"session_id":sid,"run_id":run,"reason":"user_stop"})))
        .await
        .unwrap();
    until("the stopped turn to finish", || f.events(&sid, "run.finished").len() >= 3).await;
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
            command(
                "resume-w16d",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
            ),
        )
        .await
        .unwrap();
    until("the resumed turn to finish", || f.events(&sid, "run.finished").len() >= 4).await;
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
        .any(|v| v["message"].as_str().is_some_and(|m| m.contains("it cannot see the earlier conversation"))));
    assert!(pending_backend_context(&f.service.store, &sid, "claude-bridge").unwrap().is_none());
    for index in 0..2 {
        f.service.turn_send(&f.admin,command(&format!("after-recovery-{index}"),json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"follow-up without repeating context"}]}))).await.unwrap();
        until("the follow-up to finish", || f.events(&sid, "run.finished").len() >= 5 + index).await;
        assert_eq!(
            f.events(&sid, "message.finalized").iter().rev().find(|m| m["role"] == "assistant").unwrap()["text"],
            "CONTEXT_OK"
        );
    }
    bridge.shutdown(Duration::from_secs(2)).await;
}
