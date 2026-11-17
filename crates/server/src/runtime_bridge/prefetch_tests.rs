use super::*;
use super::w11_review_tests::Fixture;
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cheap_rules_skip_before_provider_lookup_or_cli_call() {
 let f=Fixture::new();let sid=f.create();let router=TierRouter::new(f.service.load_tier_config(&sid,Tier::Low,None).unwrap()).unwrap();
 let model=ProviderPrefetchModel{registry:f.service.registry.clone(),session_id:sid,workspace_root:f._dir.path().to_owned(),timings:Default::default()};
 for query in ["hello","谢谢，晚安","Why did those two intentional commands return exit 3?","Run python tests and report results","Create hello.py containing print(1)"] {
  let result=model.decide(PrefetchPrompt{target:router.active().clone(),ledger_and_notes:"existing notes".into(),hot_files:vec![HotFile{path:"source.rs".into(),current_blob_hash:"a".repeat(64)}],recent_text_turns:vec!["previous".into()],user_text:query.into()}).await.unwrap();
  assert!(matches!(result,PrefetchDecision::Skipped{reason} if reason.starts_with("rule:")));
 }
 // No bridge is configured: a successful Skipped result proves the request did not reach CLI transport.
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_decision_backend_falls_back_to_low_and_batches_scoring_once() {
    use super::decision_settings_tests::{config,mock};
    for mode in ["missing","invalid","timeout","exhausted","positive","pass"] {
        let f=Fixture::new();let sid=f.create();let router=TierRouter::new(f.service.load_tier_config(&sid,Tier::Low,None).unwrap()).unwrap();
        // 目标行在文件后半部：本地定位必须围绕它取窗口，而不是固定 1..200。
        // The target sits in the second half of the file: local locate must center on it, not 1..200.
        let source=(1..=300).map(|i| if i==250 {"fn parser_entry() { panic!(\"parser bug\"); }".to_string()} else {format!("// filler {i}")}).collect::<Vec<_>>().join("\n");
        std::fs::write(f._dir.path().join("source.rs"),&source).unwrap();
        let (url,hits,seen,task)=mock(if mode=="invalid"{401}else if mode=="exhausted"{429}else{200},if mode=="timeout"{800}else{0},if mode=="pass"{0.1}else{0.9}).await;
        let mut cfg=config(url);if mode=="missing"{cfg.api_key_env="HARNESS_DECISION_MISSING_KEY_UNSET".into();}
        f.service.registry.configure_decision(cfg);
        f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:r#"{"action":"prefetch","slices":[{"path":"source.rs","start_line":1,"end_line":2,"reason":"needed"}]}"#.into()}]);
        let model=ProviderPrefetchModel{registry:f.service.registry.clone(),session_id:sid.clone(),workspace_root:f._dir.path().to_owned(),timings:Default::default()};
        let decision=model.decide(PrefetchPrompt{target:router.active().clone(),ledger_and_notes:"anchor: parser".into(),hot_files:vec![HotFile{path:"source.rs".into(),current_blob_hash:"a".repeat(64)},HotFile{path:"other.rs".into(),current_blob_hash:"b".repeat(64)}],recent_text_turns:vec![],user_text:"Read source.rs and diagnose the parser bug".into()}).await.unwrap();
        if mode=="pass"{assert!(matches!(decision,PrefetchDecision::Pass));assert_eq!(f.model.scripts.lock().unwrap().len(),1);}else if mode=="positive"{assert!(matches!(decision,PrefetchDecision::Prefetch{ref slices} if slices[0].path=="source.rs" && slices[0].start_line<=250 && slices[0].end_line>=250),"local locate must center on the matched line: {decision:?}");assert_eq!(f.model.scripts.lock().unwrap().len(),1,"Gemini ranking must not trigger a second serial low-model call");}else{assert!(matches!(decision,PrefetchDecision::Prefetch{..}));assert!(f.model.scripts.lock().unwrap().is_empty());}
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst),usize::from(mode!="missing"));
        if mode=="positive"{assert_eq!(seen.lock().unwrap()["questions"].as_object().unwrap().len(),4);}
        let events=f.events(&sid,"decision.completed");assert_eq!(events.iter().filter(|e|e["phase"]=="completed").count(),1);
        assert_eq!(events.last().unwrap()["fallback"],matches!(mode,"missing"|"invalid"|"timeout"|"exhausted"));
        task.abort();let _=task.await;
    }
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn cli_classifier_exceeding_ten_seconds_is_skipped_and_turn_can_continue() {
    let f = Fixture::new();
    let sid = f.create();
    let script = f._dir.path().join("slow-classifier.mjs");
    let marker = f._dir.path().join("classifier-started");
    std::fs::write(&script, format!(r#"
import readline from 'node:readline';import fs from 'node:fs';
const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({{input:process.stdin}}).on('line',line=>{{
 const r=JSON.parse(line);
 if(r.op==='initialize'){{emit({{type:'response',id:r.id,ok:true,result:{{state:'Idle',selfcheck:{{sdk:{{available:true,resume_session_at_supported:true}},cli:{{available:false}},preferred_transport:'sdk',warnings:[]}}}}}});return;}}
 emit({{type:'response',id:r.id,ok:true,result:{{accepted:true}}}});
 if(r.op!=='send_turn')return;
 fs.writeFileSync({},'called');
 setTimeout(()=>{{
  emit({{type:'event',event:'stream_message',data:{{type:'assistant',session_id:'slow',uuid:'a',message:{{content:[{{type:'text',text:'{{"action":"pass"}}'}}]}}}}}});
  emit({{type:'event',event:'turn_completed',data:{{session_id:'slow',is_error:false}}}});
 }},11500);
}});
"#, serde_json::to_string(&marker).unwrap())).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig {
        bridge_script: Some(script), auto_strip_tail_on_idle: false, ..Default::default()
    }));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry { id:"test".into(), kind:"claude-bridge".into(), base_url:"cli://fixture".into(), models:vec!["one".into()], has_key:true, provider:None });
    let router = TierRouter::new(f.service.load_tier_config(&sid,Tier::Low,None).unwrap()).unwrap();
    let model = Arc::new(ProviderPrefetchModel { registry:f.service.registry.clone(), session_id:sid.clone(), workspace_root:f._dir.path().to_owned(), timings:Default::default() });
    assert_eq!(model.decision_budget(router.active()), harness_runtime::prefetch::HARD_TIMEOUT);
    let start = tokio::time::Instant::now();
    let out = SmartSlicePrefetcher::new(model, Arc::new(NoopPrefetchEvents)).run(
        &HarnessFeatures::ultra_saver(), &router,
        PrefetchInput { input_id:harness_types::InputId::new("slow"), skip_prefetch:false, workspace_root:f._dir.path().to_owned(), ledger_and_notes:String::new(), hot_files:vec![HotFile { path:"source.rs".into(), current_blob_hash:"a".repeat(64) }], recent_text_turns:vec![], user_text:"inspect source.rs".into(), screenshots:vec![], main_supports_vision:true }
    ).await;
    assert!(marker.exists(), "real CLI transport must have received the classifier request");
    assert!(start.elapsed() >= Duration::from_secs(10));
    assert!(start.elapsed() < Duration::from_millis(11500), "must not await the late CLI reply");
    assert!(matches!(out.event, PersistentEvent::PrefetchCompleted { action:harness_types::events::PrefetchAction::Skipped, reason:Some(ref reason), .. } if reason.contains("deadline exceeded")));
    let mut main_blocks = vec![Block::Text { text:"continue main turn".into() }];
    out.append_to(&mut main_blocks);
    assert_eq!(main_blocks.len(), 1);
    assert!(bridge.claude_session_id(&sid).is_none());
    assert!(f.events(&sid,"message.finalized").is_empty());
    bridge.shutdown(Duration::from_millis(100)).await;
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn cli_low_binding_is_called_in_isolated_toolless_classifier() {
    let f=Fixture::new();let sid=f.create();
    let script=f._dir.path().join("classifier.mjs");
    std::fs::write(&script,r#"
import readline from 'node:readline';const emit=x=>console.log(JSON.stringify(x));
readline.createInterface({input:process.stdin}).on('line',line=>{
 const r=JSON.parse(line),p=r.params??{};
 if(r.op==='initialize'){emit({type:'response',id:r.id,ok:true,result:{state:'Idle',selfcheck:{sdk:{available:true,resume_session_at_supported:true},cli:{available:false},preferred_transport:'sdk',warnings:[]}}});return;}
 emit({type:'response',id:r.id,ok:true,result:{accepted:true}});if(r.op!=='send_turn')return;
 if(p.mcp_servers||p.model!=='one'||p.max_thinking_tokens!==0)throw Error('classifier transport/model/tools mismatch');
 const text='{"action":"prefetch","slices":[{"path":"source.rs","start_line":1,"end_line":2,"reason":"needed"}]}';
 emit({type:'event',event:'stream_message',data:{type:'assistant',session_id:'classifier-only',uuid:'anchor',message:{content:[{type:'text',text}]}}});
 emit({type:'event',event:'stream_message',data:{type:'result',is_error:false,result:text}});
 emit({type:'event',event:'turn_completed',data:{session_id:'classifier-only',is_error:false}});emit({type:'event',event:'state_changed',data:{to:'Idle'}});
});
"#).unwrap();
    let bridge=Arc::new(ClaudeBridge::new(harness_providers::ClaudeBridgeConfig{bridge_script:Some(script),auto_strip_tail_on_idle:false,..Default::default()}));
    f.service.registry.set_claude_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry{id:"test".into(),kind:"claude-bridge".into(),base_url:"cli://fixture".into(),models:vec!["one".into()],has_key:true,provider:None});
    let router=TierRouter::new(f.service.load_tier_config(&sid,Tier::Low,None).unwrap()).unwrap();
    let target=router.active().clone();
    let model=ProviderPrefetchModel{registry:f.service.registry.clone(),session_id:sid.clone(),workspace_root:f._dir.path().to_owned(),timings:Default::default()};
    let decision=tokio::time::timeout(Duration::from_secs(5),model.decide(PrefetchPrompt{target,ledger_and_notes:"task active".into(),hot_files:vec![HotFile{path:"source.rs".into(),current_blob_hash:"a".repeat(64)}],recent_text_turns:vec![],user_text:"inspect source".into()})).await.unwrap().unwrap();
    assert!(matches!(decision,PrefetchDecision::Prefetch{slices} if slices[0].path=="source.rs"));
    assert!(bridge.claude_session_id(&sid).is_none(),"classifier must not mutate the main native session");
    assert!(f.events(&sid,"message.finalized").is_empty());
    bridge.shutdown(Duration::from_millis(100)).await;
}
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn low_locate_setting_keeps_the_legacy_low_model_coordinate_path() {
    use super::decision_settings_tests::{config,mock};
    let f=Fixture::new();let sid=f.create();let router=TierRouter::new(f.service.load_tier_config(&sid,Tier::Low,None).unwrap()).unwrap();
    let source=(1..=300).map(|i| if i==250 {"fn parser_entry() {}".to_string()} else {format!("// filler {i}")}).collect::<Vec<_>>().join("\n");
    std::fs::write(f._dir.path().join("source.rs"),&source).unwrap();
    let (url,_hits,_seen,task)=mock(200,0,0.9).await;
    let mut cfg=config(url);cfg.prefetch_locate="low".into();
    f.service.registry.configure_decision(cfg);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:r#"{"action":"prefetch","slices":[{"path":"source.rs","start_line":3,"end_line":9,"reason":"located by low model"}]}"#.into()}]);
    let model=ProviderPrefetchModel{registry:f.service.registry.clone(),session_id:sid.clone(),workspace_root:f._dir.path().to_owned(),timings:Default::default()};
    let decision=model.decide(PrefetchPrompt{target:router.active().clone(),ledger_and_notes:"anchor: parser".into(),hot_files:vec![HotFile{path:"source.rs".into(),current_blob_hash:"a".repeat(64)}],recent_text_turns:vec![],user_text:"Read source.rs and diagnose the parser bug".into()}).await.unwrap();
    assert!(matches!(decision,PrefetchDecision::Prefetch{ref slices} if slices.len()==1 && slices[0].start_line==3 && slices[0].end_line==9 && slices[0].reason=="located by low model"),"low locate must use the model coordinates: {decision:?}");
    assert!(f.model.scripts.lock().unwrap().is_empty(),"the low model must be called once in low locate mode");
    task.abort();let _=task.await;
}

// 观察缓冲只覆盖真实成功的 read / h.read 调用，并留档工具入参供覆盖判定。
// Observation buffers only see successful read / h.read calls, plus tool arguments for coverage.
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn successful_read_tool_calls_are_recorded_for_the_outcome_log() {
    let f=Fixture::new();let sid=f.create();
    let root=f.service.resolve_workspace_path("isolated").unwrap();
    let body=(1..=60).map(|i|format!("line {i}")).collect::<Vec<_>>().join("\n");
    std::fs::write(root.join("source.rs"),&body).unwrap();
    let observations=crate::prefetch_outcome::TurnObservations::default();
    // 关掉 rationale，让测试只关心观察本身。/ Disable rationale so the test only covers observation.
    let mut features=HarnessFeatures::ultra_saver();features.enable_rationale=false;
    let mut runner=SessionToolRunner::new(sid.clone(),"isolated".into(),root.clone(),
        f.service.store.clone(),Arc::new(Mutex::new(features)),
        Arc::new(Mutex::new("auto_approve".into())),f.service.dispatcher.clone(),f.service.permissions.clone());
    runner.attach_observations(observations.clone());
    let ranged=runner.execute(CallId::new("r1"),"read".into(),json!({"path":"source.rs","start":10,"end":20}),CancellationToken::new()).await;
    assert!(!ranged.is_error,"{}",ranged.output);
    let whole=runner.execute(CallId::new("r2"),"h.read".into(),json!({"path":"source.rs"}),CancellationToken::new()).await;
    assert!(!whole.is_error,"{}",whole.output);
    let missed=runner.execute(CallId::new("r3"),"read".into(),json!({"path":"missing.rs","start":1,"end":2}),CancellationToken::new()).await;
    assert!(missed.is_error,"a failed read must not be recorded");
    let other=runner.execute(CallId::new("r4"),"grep".into(),json!({"pattern":"BudgetLedger","path":"source.rs"}),CancellationToken::new()).await;
    assert!(!other.is_error,"{}",other.output);
    let (reads,tool_inputs)=observations.drain();
    assert_eq!(reads.len(),2,"only successful read/h.read calls are observed: {reads:?}");
    assert_eq!((reads[0].path.as_str(),reads[0].start_line,reads[0].end_line),("source.rs",Some(10),Some(20)));
    assert_eq!((reads[1].path.as_str(),reads[1].start_line,reads[1].end_line),("source.rs",None,None));
    assert!(tool_inputs.contains("BudgetLedger"),"tool arguments must be kept for identifier checks");
    let slices=vec![harness_types::PrefetchedSlice{path:"source.rs".into(),start_line:1,end_line:40,rev_short:"rev".into(),verbatim_lines:String::new(),reason:"test".into()}];
    let report=crate::prefetch_outcome::classify(&slices,&reads,crate::prefetch_outcome::TurnSignals::default());
    assert_eq!(report.files[0].verdict,crate::prefetch_outcome::Verdict::Miss,"整文件读取无行号，按越界处理: {report:?}");
}
// 事件只在真的注入了切片时写；未做预取的回合不写。
// The event is written only when slices were injected; no-prefetch turns write nothing.
#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn prefetch_outcome_event_is_written_only_for_injected_slices() {
    let f=Fixture::new();let sid=f.create();
    let read=|path:&str,start:Option<u32>,end:Option<u32>|crate::prefetch_outcome::ObservedRead{path:path.into(),start_line:start,end_line:end};
    let signals=crate::prefetch_outcome::TurnSignals{final_text:"",tool_inputs:""};
    let slices=vec![harness_types::PrefetchedSlice{path:"source.rs".into(),start_line:1,end_line:40,rev_short:"rev".into(),verbatim_lines:"fn budget_guard() {}".into(),reason:"test".into()}];
    write_prefetch_outcome(&f.service.dispatcher,&sid,"inp_1","run_1","succeeded",&[],&[read("source.rs",Some(1),Some(2))],signals);
    assert!(f.events(&sid,"prefetch.outcome").is_empty(),"no injection means no event");
    write_prefetch_outcome(&f.service.dispatcher,&sid,"inp_1","run_1","succeeded",&slices,&[
        read("source.rs",Some(5),Some(9)),
        read("other.rs",None,None),
    ],signals);
    let events=f.events(&sid,"prefetch.outcome");
    assert_eq!(events.len(),1);
    let event=&events[0];
    assert_eq!(event["schema_version"],2);
    assert_eq!(event["input_id"],"inp_1");
    assert_eq!(event["run_id"],"run_1");
    assert_eq!(event["turn_status"],"succeeded");
    assert_eq!(event["counts"],json!({"covered":0,"covered_used":0,"unused":0,"redundant":1,"miss":0,"miss_file":1}));
    assert_eq!(event["files"][0]["verdict"],"redundant_read");
    assert_eq!(event["miss_files"][0]["path"],"other.rs");
    assert_eq!(event["whole_file_reads"],1);
    assert!(!event["notes"].as_array().unwrap().is_empty());
    // 没读、回答引用了切片行号：记 covered_used；什么都没读也没引用：记 covered/unused。
    // No re-read but the answer cites a slice line → covered_used; otherwise covered/unused.
    write_prefetch_outcome(&f.service.dispatcher,&sid,"inp_2","run_2","succeeded",&slices,&[],
        crate::prefetch_outcome::TurnSignals{final_text:"see source.rs:12",tool_inputs:""});
    write_prefetch_outcome(&f.service.dispatcher,&sid,"inp_3","run_3","failed",&slices,&[],signals);
    let events=f.events(&sid,"prefetch.outcome");
    assert_eq!(events.len(),3);
    assert_eq!(events[1]["counts"]["covered_used"],1);
    assert_eq!(events[1]["counts"]["covered"],1);
    assert_eq!(events[1]["files"][0]["line_reference"],true);
    assert_eq!(events[2]["counts"]["unused"],1);
    assert_eq!(events[2]["counts"]["covered"],1);
    assert_eq!(events[2]["turn_status"],"failed");
}
