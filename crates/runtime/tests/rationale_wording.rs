use harness_runtime::{ContextAssemblyConfig, TowerEngine};
use harness_types::{HarnessFeatures, RequestCapabilities};
#[test]
fn fresh_prefix_has_optional_rationale_and_legacy_prefix_is_preserved_until_new_epoch() {
    let features = HarnessFeatures::ultra_saver();
    let caps = RequestCapabilities::native_api(300);
    let mut engine = TowerEngine::new(ContextAssemblyConfig::default());
    let fresh = engine.assemble_request(&features, &caps, &[], &[], &[], true);
    fn descriptions(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Object(m) => {
                for (k, v) in m {
                    if k == "description" {
                        if let Some(s) = v.as_str() {
                            out.push(s.into());
                        }
                    } else {
                        descriptions(v, out);
                    }
                }
            }
            serde_json::Value::Array(a) => {
                for v in a {
                    descriptions(v, out);
                }
            }
            _ => {}
        }
    }
    let mut desc = Vec::new();
    descriptions(&fresh.tools_schema, &mut desc);
    let text = format!("{}\n{}", fresh.system_layers.join("\n"), desc.join("\n")).to_lowercase();
    for word in ["思考", "thinking", "reasoning", "思维链", "记录你的推理"] {
        assert!(!text.contains(word), "model-facing contract contains {word}: {text}");
    }
    assert!(!text.contains("[rationale_spec]"));
    let assert_optional = |schema: &serde_json::Value| {
        let parameters = &schema["tools"][0]["parameters"];
        assert_eq!(parameters["properties"]["rationale"]["type"], "string");
        assert!(parameters["properties"]["rationale"]["minLength"].is_null());
        assert!(!parameters["required"].as_array().unwrap().iter().any(|field| field == "rationale"));
    };
    assert_optional(&fresh.tools_schema);
    // The request as an earlier release stored it.
    let mut old = serde_json::json!({
        "epoch_no": fresh.epoch_no,
        "system_layers": fresh.system_layers,
        "tools_schema": fresh.tools_schema,
        "messages": fresh.messages,
    });
    old["system_layers"][0] =
        serde_json::json!("old epoch contract: 已排除死胡同\n\n[RATIONALE_SPEC] rationale is required");
    let old_params = &mut old["tools_schema"]["tools"][0]["parameters"];
    old_params["required"].as_array_mut().unwrap().push(serde_json::json!("rationale"));
    old_params["properties"]["rationale"]["minLength"] = serde_json::json!(15);
    engine.retain_legacy_prompt_from_canonical(&serde_json::to_vec(&old).unwrap());
    let held = engine.assemble_request(&features, &caps, &[], &[], &[], false);
    let old_layers: Vec<String> = serde_json::from_value(old["system_layers"].clone()).unwrap();
    assert_eq!(held.system_layers, old_layers);
    assert_eq!(serde_json::to_vec(&held.tools_schema).unwrap(), serde_json::to_vec(&old["tools_schema"]).unwrap());
    let saved = serde_json::to_vec(engine.state()).unwrap();
    let state = serde_json::from_slice(&saved).unwrap();
    let mut restarted = TowerEngine::from_snapshot(ContextAssemblyConfig::default(), state);
    assert_eq!(restarted.assemble_request(&features, &caps, &[], &[], &[], false).prefix_blob, held.prefix_blob);
    restarted.state_mut().epoch_no += 1;
    let next = restarted.assemble_request(&features, &caps, &[], &[], &[], false);
    assert!(!next.system_layers[0].contains("已排除死胡同"));
    assert!(!next.system_layers[0].contains("[RATIONALE_SPEC]"));
    assert_optional(&next.tools_schema);
}
