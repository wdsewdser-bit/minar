use super::*;
use super::w11_review_tests::Fixture;
use harness_types::TokenUsage;
fn ui2_command(id:&str,mut params:Value)->Value {params["command"]=json!({"id":id,"created_at_ms":auth::now_ms()});params}
async fn ui2_wait(f:&Fixture,sid:&str) {for _ in 0..400 {if f.service.store.list_events(sid,0,1000).unwrap().iter().any(|e|e.event_type=="run.finished"){return;}tokio::time::sleep(Duration::from_millis(10)).await;}panic!("run did not finish");}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn ui2_attachment_display_original_paged_and_history_keep_model_expansion() {
    let f=Fixture::new();let sid=f.create();
    let a=f.service.store.put_attachment(&sid,"att_ui2","notes.txt","text/plain",b"untrusted file",auth::now_ms()).unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:"done".into()},ModelEvent::Finished{finish_reason:"stop".into(),native_finish_reason:None}]);
    let accepted=f.service.turn_send(&f.admin,ui2_command("ui2-file",json!({"session_id":sid,"content":[{"type":"text","text":"用户原文\n"}],"attachments":[a.id],"skip_prefetch":true}))).await.unwrap();
    ui2_wait(&f,&sid).await;
    let view=f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    let user=view["messages"].as_array().unwrap().iter().find(|m|m["role"]=="user").unwrap();assert_eq!(user["text"],"用户原文\n");assert_eq!(user["attachments"][0]["name"],"notes.txt");
    let mid=user["message_id"].as_str().unwrap();
    assert_eq!(f.service.dispatcher.message_content(json!({"session_id":sid,"message_id":mid})).unwrap()["text"],"用户原文\n");
    for e in f.service.store.list_events(&sid,0,1000).unwrap().into_iter().filter(|e|e.event_type=="input.enqueued" || e.event_type=="message.finalized") {
        let mut event=json!({"type":e.event_type,"stream_id":sid,"seq":e.seq.to_string(),"data":e.payload_json});f.service.dispatcher.project_event(&mut event).unwrap();assert!(!event["data"]["text"].as_str().unwrap_or("").contains("[User file attachment:"));
    }
    assert!(serde_json::to_string(&f.model.requests.lock().unwrap()[0]).unwrap().contains("[User file attachment:"));let _=accepted;
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn ui2_durable_parts_preserve_text_reasoning_tool_text_order() {
    let f=Fixture::new();let sid=f.create();let state=Arc::new(Mutex::new(TurnLiveState{message_id:"m".into(),last_step_id:String::new(),step_has_emitted:false,run_started_emitted:true,rev:0,text:String::new(),reasoning:String::new()}));
    let mut stream=LiveBridgeStream{inner:Box::pin(futures_util::stream::iter(vec![Ok(ModelEvent::ReasoningDelta{text:"think".into()}),Ok(ModelEvent::TextDelta{text:"before".into()}),Ok(ModelEvent::TextDelta{text:"after".into()})])),dispatcher:f.service.dispatcher.clone(),session_id:sid.clone(),step_id:"step".into(),live_state:state,provider_id:"test".into(),model_id:"one".into(),context_window:Some(100),run_id:"ui2-run".into()};
    use futures_util::StreamExt;
    stream.next().await;stream.next().await;
    append_observed_event(&f.service.dispatcher,&sid,"tool.state",None,json!({"call_id":"tool","state":"running","name":"read"}),None,auth::now_ms());
    stream.next().await;
    let events=f.service.store.list_events(&sid,0,1000).unwrap();let ordered:Vec<_>=events.iter().filter(|e|e.event_type=="message.part"||e.event_type=="tool.state").map(|e|if e.event_type=="tool.state"{"tool".into()}else{e.payload_json["text"].as_str().unwrap().to_owned()}).collect();assert_eq!(ordered,vec!["think","before","tool","after"]);
    let replay=f.service.store.list_events(&sid,0,1000).unwrap();assert_eq!(events,replay);
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn ui2_context_usage_event_and_query_reuse_canonical_input() {
 let f=Fixture::new();let sid=f.create();
 f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:"done".into()},ModelEvent::Usage{usage:TokenUsage{input_tokens:100,cache_read_tokens:200,cache_write_tokens:50,cache_write_known:true,..Default::default()}}]);
 f.service.turn_send(&f.admin,ui2_command("ui2-context",json!({"session_id":sid,"content":[{"type":"text","text":"test"}],"skip_prefetch":true}))).await.unwrap();ui2_wait(&f,&sid).await;
 let observed=f.events(&sid,"context.usage");assert!(!observed.is_empty());assert_eq!(observed[0]["context_tokens"],350);assert_eq!(observed[0]["source"],"reported_canonical");
 let result=f.service.usage_get(json!({"session_id":sid})).unwrap();assert_eq!(result["context_usage"]["context_tokens"],350);assert_eq!(result["context_usage"]["source"],"reported_canonical");
 let window=f.service.registry.model_window("claude-bridge","claude-haiku-5-5").unwrap();assert!(window>0);assert_eq!(f.service.registry.context_usage_value("claude-bridge","claude-haiku-5-5",window/2,"reported_canonical")["used_percent"],50.0);
}
#[tokio::test]
async fn ui2_context_and_provider_class_queries() {
 let f=Fixture::new();let sid=f.create();let value=f.service.usage_get(json!({"session_id":sid})).unwrap();assert_eq!(value["current_provider"]["provider_class"],"custom_api");assert_eq!(value["current_provider"]["cache_only"],true);assert!(value["current_provider"]["quota_bucket_ids"].as_array().unwrap().is_empty());assert_eq!(value["context_usage"]["source"],"local_estimated");assert!(value["context_usage"]["context_window"].is_null());
 assert_eq!(crate::usage::provider_class("claude-bridge"),"claude-bridge");assert_eq!(crate::usage::provider_class("chatgpt"),"gpt");assert_eq!(crate::usage::provider_class("agy"),"agy");
 let gpt=value["quota_buckets"].as_array().unwrap().iter().find(|b|b["provider_id"]=="chatgpt").unwrap();assert!(gpt["five_hour"]["used_percent"].is_null());assert_eq!(gpt["unavailable_reason"],"暂无数据");
 f.shutdown().await;
}

#[tokio::test]
async fn ui2_models_default_enabled_filter_persist_and_protect_tier() {
    let f=Fixture::new();
    assert_eq!(f.service.model_list(json!({}))["items"].as_array().unwrap().len(),2);
    let err=f.service.model_set_enabled(&f.admin,json!({"provider_id":"test","model_id":"one","enabled":false})).await.unwrap_err();
    assert_eq!(err.message,"MODEL_TIER_BOUND");
    f.service.model_set_enabled(&f.admin,json!({"provider_id":"test","model_id":"two","enabled":false})).await.unwrap();
    assert_eq!(f.service.model_list(json!({}))["items"].as_array().unwrap().len(),1);
    let all=f.service.model_list(json!({"include_disabled":true}));assert_eq!(all["items"][1]["enabled"],false);
    let registry=ProviderRegistry::new(f.service.dispatcher.clone());registry.set_store(f.service.store.clone());
    assert!(!registry.model_enabled("test","two"));assert!(registry.model_enabled("test","new-model"));
    assert_eq!(f.service.tier_list().unwrap()["available_models"].as_array().unwrap().len(),1);
}
#[tokio::test]
async fn ui2_delete_requires_confirmation_retains_invalid_references() {
    let f=Fixture::new();let sid=f.create();
    let path=f._dir.path().join("config.json");
    let spec=harness_providers::catalog::ProviderConfig{id:"test".into(),kind:"anthropic".into(),base_url:"https://example.invalid".into(),api_key_env:"HARNESS_UI2_DELETE_FIXTURE".into(),models:vec!["one".into()]};
    std::fs::write(&path,json!({"providers":[spec]}).to_string()).unwrap();
    f.service.registry.configure_catalog(path.clone(),vec![spec]);
    f.service.store.write_with({let sid=sid.clone();move|tx,_|{tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.explicit_model','test/one') WHERE id=?1",[sid])?;Ok(())}}).unwrap();
    let pending=f.service.provider_delete(&f.admin,json!({"provider_id":"test"})).await.unwrap();
    assert_eq!(pending["confirmation_required"],true);assert!(!pending["references"].as_array().unwrap().is_empty());
    let result=f.service.provider_delete(&f.admin,json!({"provider_id":"test","force":true})).await.unwrap();
    assert_eq!(result["deleted"],true);assert!(f.service.registry.get_provider("test").is_none());
    assert_eq!(f.service.tier_list().unwrap()["tiers"][0]["primary"]["selection_status"],"provider_deleted");
    assert_eq!(f.service.session_get(json!({"session_id":sid})).unwrap()["summary"]["selection_status"],"provider_deleted");
    let restarted=f.restart();
    let err=restarted.turn_send(&f.admin,ui2_command("ui2-deleted-send",json!({"session_id":sid,"content":[{"type":"text","text":"blocked"}],"skip_prefetch":true}))).await.unwrap_err();assert_eq!(err.message,"PROVIDER_DELETED_RESELECT");
    let providers=f.service.provider_list();
    let providers=providers["items"].as_array().unwrap();
    assert!(providers.iter().all(|p|p["provider_id"]!="test"));
    assert_eq!(providers.iter().filter(|p|p["provider_id"]=="chatgpt").count(),1);
    let disk:Value=serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();assert_eq!(disk["providers"],json!([]));
    f.shutdown().await;
}
#[tokio::test]
async fn ui2_pending_submission_blocks_force_delete() {
    let f=Fixture::new();f.service.pending_submissions.lock().unwrap().insert("pending".into(),1);
    assert_eq!(f.service.provider_delete(&f.admin,json!({"provider_id":"test","force":true})).await.unwrap_err().message,"PROVIDER_BUSY");
}
#[cfg(windows)]
#[tokio::test]
async fn ui2_delete_single_saved_decision_key() {
    let f=Fixture::new();let path=f._dir.path().join("config.json");std::fs::write(&path,"{}").unwrap();
    f.service.registry.configure_catalog(path,vec![]);
    let r=f.service.registry.decision_set(&f.admin,json!({"config":{},"api_key":"ui2-fixture-key-one\nui2-fixture-key-two"})).unwrap();
    let id=r["saved_keys"][0]["key_id"].clone();assert_eq!(r["saved_keys"].as_array().unwrap().len(),2);
    let r=f.service.registry.decision_key_delete(&f.admin,json!({"key_id":id})).unwrap();
    assert_eq!(r["saved_keys"].as_array().unwrap().len(),1);assert_eq!(r["saved_keys"][0]["suffix"],"-two");
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_table_folds_variants_and_expands_on_request() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "folded".into(),
        kind: "responses".into(),
        base_url: "https://example.invalid".into(),
        models: vec![
            "gemini-4-argon-high".into(),
            "gemini-4-argon-low".into(),
            "gemini-4-argon-medium".into(),
        ],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    let list = f.service.model_list(json!({"provider_id": "folded"}));
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["model_id"], "gemini-4-argon");
    assert_eq!(
        items[0]["supported_thinking_levels"],
        json!(["low", "medium", "high"])
    );

    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "ok".into() },
        ModelEvent::Finished {
            finish_reason: "stop".into(),
            native_finish_reason: None,
        },
    ]);
    f.service
        .turn_send(
            &f.admin,
            ui2_command(
                "folded-turn",
                json!({
                    "session_id": sid,
                    "content": [{"type": "text", "text": "hi"}],
                    "model_override": "folded/gemini-4-argon",
                    "thinking_override": "high",
                    "skip_prefetch": true
                }),
            ),
        )
        .await
        .unwrap();
    ui2_wait(&f, &sid).await;
    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.last().unwrap().model_id, "gemini-4-argon-high");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unified_table_override_precedence_and_rpc_persistence() {
    let f = Fixture::new();
    f.service.registry.register(ProviderEntry {
        id: "openai".into(),
        kind: "responses".into(),
        base_url: "https://example.invalid".into(),
        models: vec!["gpt-6.1-sol".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    // 1. Builtin
    assert_eq!(
        f.service.registry.model_window("openai", "gpt-6.1-sol"),
        Some(256_000)
    );
    // 2. Dynamic beats Builtin
    f.service.registry.catalog.set_test_state(
        "openai",
        json!({
            "available": true,
            "models": ["gpt-6.1-sol"],
            "model_capabilities": {
                "gpt-6.1-sol": {
                    "display_name": "GPT-6.1 Sol Dynamic",
                    "context_window": 384000,
                    "supports_vision": false,
                    "default_cache_ttl_secs": 600
                }
            }
        }),
    );
    assert_eq!(
        f.service.registry.model_window("openai", "gpt-6.1-sol"),
        Some(384_000)
    );
    // 3. Config override beats Dynamic
    let mut cfg_ovr = BTreeMap::new();
    let mut inner = BTreeMap::new();
    inner.insert(
        "gpt-6.1-sol".to_owned(),
        harness_providers::ModelCapabilityOverride {
            context_window: Some(500_000),
            ..Default::default()
        },
    );
    cfg_ovr.insert("openai".to_owned(), inner);
    f.service.registry.set_config_model_overrides(cfg_ovr);
    assert_eq!(
        f.service.registry.model_window("openai", "gpt-6.1-sol"),
        Some(500_000)
    );
    // 4. Meta override via model.set_enabled beats Config + Dynamic + Builtin and persists
    let updated = f
        .service
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id": "openai",
                "model_id": "gpt-6.1-sol",
                "override": {
                    "display_name": "GPT-6.1 Sol Custom",
                    "context_window": 900000,
                    "supports_vision": true,
                    "default_cache_ttl_secs": 1800,
                    "prices": {
                        "input": 3.0,
                        "output": 12.0,
                        "cache_read": 0.3,
                        "cache_write_5m": 3.75,
                        "cache_write_1h": 6.0
                    }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated["capability"]["context_window"], 900_000);
    assert_eq!(updated["capability"]["display_name"], "GPT-6.1 Sol Custom");
    assert_eq!(updated["capability"]["source"], "override");
    let listed = f.service.model_list(json!({"provider_id": "openai"}));
    assert_eq!(listed["items"][0]["context_window"], 900_000);
    assert_eq!(listed["items"][0]["default_cache_ttl_secs"], 1800);
    assert_eq!(listed["items"][0]["prices"]["input"], 3.0);
    let decision = f.service.registry.decision.config();
    assert_eq!(decision.prefetch_prices["openai/gpt-6.1-sol"].input, 3.0);
    assert!(!f.service.registry.decision.stored_config().prefetch_prices.contains_key("openai/gpt-6.1-sol"));

    // 5. features.set model_overrides & features.get roundtrip + clearing override
    f.service
        .features_set(
            &f.admin,
            ui2_command(
                "feat-ovr",
                json!({
                    "scope": "machine",
                    "model_overrides": {
                        "openai/gpt-6.1-sol": {
                            "context_window": 1024000
                        }
                    }
                }),
            ),
        )
        .await
        .unwrap();
    let fg = f.service.features_get(json!({"scope": "machine"})).unwrap();
    assert_eq!(
        fg["model_overrides"]["openai"]["gpt-6.1-sol"]["context_window"],
        1_024_000
    );
    assert_eq!(
        f.service.registry.model_window("openai", "gpt-6.1-sol"),
        Some(1_024_000)
    );
    // Clear meta override -> falls back to Config (500_000)
    f.service
        .model_set_enabled(
            &f.admin,
            json!({
                "provider_id": "openai",
                "model_id": "gpt-6.1-sol",
                "override": null
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        f.service.registry.model_window("openai", "gpt-6.1-sol"),
        Some(500_000)
    );
}
