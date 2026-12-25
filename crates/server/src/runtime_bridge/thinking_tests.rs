use super::test_support::{command, Fixture};
use super::*;
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn thinking_summary_streams_persists_tokens_and_survives_restart() {
    let f = Fixture::new();
    let sid = f.create();
    let script = f._dir.path().join("thinking-bridge.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';import {existsSync} from 'node:fs';const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});if(r.op!=='send_turn')return;
 if(p.effort!=='high'||p.max_thinking_tokens!==8192)throw Error('per-turn thinking was not high');
 const stream=data=>emit({type:'event',event:'stream_message',data});
 stream({type:'stream_event',event:{type:'content_block_delta',index:0,delta:{type:'thinking_delta',thinking:'public summary'}}});
 // The live block is gone once the answer is final: hold the answer until the test has seen the block.
 const finish=()=>{
 if(!existsSync(new URL('./seen',import.meta.url)))return setTimeout(finish,10);
 stream({type:'assistant',session_id:'thinking-test',uuid:'anchor',message:{model:'haiku',content:[{type:'thinking',thinking:'public summary',signature:'signature'},{type:'text',text:'answer'}]}});
 stream({type:'result',is_error:false,result:'answer',usage:{input_tokens:4,output_tokens:42,output_tokens_details:{thinking_tokens:37}}});
 emit({type:'event',event:'turn_completed',data:{session_id:'thinking-test',safe_rewind_anchor:'anchor',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
 };
 finish();
});
"#).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script),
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
    f.service.turn_send(&f.admin,command("high",json!({"session_id":sid,"skip_prefetch":true,"thinking_override":"high","content":[{"type":"text","text":"reason"}]}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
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
            if replay
                .notifications
                .iter()
                .flat_map(|n| n["params"]["live_blocks"].as_array().into_iter().flatten())
                .any(|b| b["reasoning"] == "public summary")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::fs::write(f._dir.path().join("seen"), "").unwrap();
    f.finalized(&sid).await;
    let tokens: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT raw_thinking_tokens FROM message WHERE session_id=?1 AND role='assistant'",
                [&sid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(tokens, 37);
    let messages = f.events(&sid, "message.finalized");
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["reasoning"], "public summary");
    assert_eq!(assistant["raw_thinking_tokens"], 37);
    let restored = f.restart();
    let response = restored.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    let saved = response["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(saved["reasoning"], "public summary");
    assert_eq!(saved["raw_thinking_tokens"], 37);
    bridge.shutdown(Duration::from_millis(100)).await;
}
