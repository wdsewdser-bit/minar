use super::{
    test_support::{command, until, Fixture},
    *,
};
use harness_providers::{ClaudeBridgeConfig, ClaudeChannel};

#[harness_fixture_test::test]
async fn claude_channel_defaults_to_sdk_and_persists_without_starting_a_cli() {
    let f = Fixture::new();
    let registry = &f.service.registry;
    let bridge = Arc::new(ClaudeBridge::new(Default::default()));
    registry.set_claude_bridge(bridge.clone());
    assert_eq!(registry.claude_channel_get()["channel"], "sdk");
    assert!(registry.claude_channel_set(&f.admin, json!({"channel":"cli"})).is_err());
    assert_eq!(
        registry.claude_channel_set(&f.admin, json!({"channel":"sdk_harness"})).unwrap()["channel"],
        "sdk_harness"
    );
    assert_eq!(bridge.channel(), ClaudeChannel::SdkHarness);

    let reopened = ProviderRegistry::new(f.service.dispatcher.clone());
    reopened.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    reopened.set_store(f.service.store.clone());
    assert_eq!(reopened.claude_channel_get()["channel"], "sdk_harness");
    assert_eq!(
        reopened.claude_channel_set(&f.admin, json!({"channel":"interactive_cli"})).unwrap()["channel"],
        "interactive_cli"
    );
    assert!(!reopened.claude_bridge().unwrap().capabilities().supports_vision);
    assert_eq!(reopened.claude_channel_set(&f.admin, json!({"channel":"sdk"})).unwrap()["channel"], "sdk");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn e_fable_dropdown_id_survives_session_storage_and_sdk_wire_without_alias() {
    let f = Fixture::new();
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
    let sid=f.service.session_create(&f.admin,command("fable-session",json!({"workspace_id":"isolated","baseline_tier":"low","explicit_model":format!("test/{selected}"),"thinking":"low"}))).unwrap()["session_id"].as_str().unwrap().to_owned();
    let stored: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT model_id FROM session WHERE id=?1", [&sid], |r| r.get(0))?))
        .unwrap();
    assert_eq!(stored, *selected);
    f.service
        .turn_send(
            &f.admin,
            command(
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
    let f = Fixture::new();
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
    f.service.turn_send(&f.admin,command("cache-and-model",json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"cache and actual model"}]}))).await.unwrap();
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
    let f = Fixture::new();
    let sid = f.create();
    let gate = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(gate.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ReasoningDelta { text: "visible thinking".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "thinking-live",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"think"}]}),
            ),
        )
        .await
        .unwrap();
    until("live thinking", || !f.service.dispatcher.live_message_ids(&sid).is_empty()).await;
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
            Default::default(),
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
