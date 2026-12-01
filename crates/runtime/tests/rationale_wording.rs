use harness_runtime::{TowerEngine,ContextAssemblyConfig};
use harness_types::{HarnessFeatures,RequestCapabilities};
#[test]
fn fresh_model_facing_contract_has_only_operation_language_and_upgrade_waits_for_epoch() {
    let features=HarnessFeatures::ultra_saver();let caps=RequestCapabilities::native_api(300);
    let mut engine=TowerEngine::new(ContextAssemblyConfig::default());
    let fresh=engine.assemble_request(&features,&caps,&[],&[],&[],true);
    fn descriptions(v:&serde_json::Value,out:&mut Vec<String>){match v {serde_json::Value::Object(m)=>for(k,v)in m{if k=="description"{if let Some(s)=v.as_str(){out.push(s.into());}}else{descriptions(v,out);}},serde_json::Value::Array(a)=>for v in a{descriptions(v,out);},_=>{}}}
    let mut desc=Vec::new();descriptions(&fresh.tools_schema,&mut desc);
    let text=format!("{}\n{}",fresh.system_layers.join("\n"),desc.join("\n")).to_lowercase();
    for word in ["思考","thinking","reasoning","思维链","记录你的推理"] {assert!(!text.contains(word),"model-facing contract contains {word}: {text}");}
    assert!(text.contains("本次操作的用途、不采用的做法和预期结果"));assert_eq!(fresh.tools_schema["tools"][0]["parameters"]["properties"]["rationale"]["minLength"],15);
    // Simulate a real prior canonical envelope, not a rewritten active prefix.
    let mut old:serde_json::Value=serde_json::from_slice(&fresh.canonical_bytes).unwrap();
    old["system_layers"][0]=serde_json::json!("old epoch contract: 已排除死胡同");
    engine.retain_legacy_prompt_from_canonical(&serde_json::to_vec(&old).unwrap());
    let held=engine.assemble_request(&features,&caps,&[],&[],&[],false);
    assert_eq!(held.system_layers[0],"old epoch contract: 已排除死胡同");
    let saved=serde_json::to_vec(engine.state()).unwrap();let state=serde_json::from_slice(&saved).unwrap();
    let mut restarted=TowerEngine::from_snapshot(ContextAssemblyConfig::default(),state);
    assert_eq!(restarted.assemble_request(&features,&caps,&[],&[],&[],false).prefix_blob,held.prefix_blob);
    restarted.state_mut().epoch_no+=1;
    let next=restarted.assemble_request(&features,&caps,&[],&[],&[],false);
    assert!(!next.system_layers[0].contains("已排除死胡同"));assert!(next.system_layers[0].contains("操作说明"));
}
