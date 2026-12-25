//! The system prompt asks for a short reason with every tool call.

use harness_runtime::{ContextAssemblyConfig, TowerEngine};
use harness_types::{HarnessFeatures, RequestCapabilities};

#[test]
fn the_prompt_leaves_the_rationale_optional() {
    let features = HarnessFeatures::ultra_saver();
    let caps = RequestCapabilities::native_api(300);
    let mut engine = TowerEngine::new(ContextAssemblyConfig::default());
    let fresh = engine.assemble_request(&features, &caps, &[], &[], true);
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
    let parameters = &fresh.tools_schema["tools"][0]["parameters"];
    assert_eq!(parameters["properties"]["rationale"]["type"], "string");
    assert!(parameters["properties"]["rationale"]["minLength"].is_null());
    assert!(!parameters["required"].as_array().unwrap().iter().any(|field| field == "rationale"));
}

#[test]
fn a_continued_delegation_keeps_the_prompt_of_its_run_until_the_next_window() {
    let features = HarnessFeatures::ultra_saver();
    let caps = RequestCapabilities::native_api(300);
    let mut engine = TowerEngine::new(ContextAssemblyConfig::default());
    let fresh = engine.assemble_request(&features, &caps, &[], &[], true);
    let layers = vec!["Prompt of the run".to_owned()];
    let schema = serde_json::json!({"tools": [{"name": "read"}]});
    engine.state_mut().inherited_prompt_prefix = Some((fresh.epoch_no, layers.clone(), schema.clone()));
    let held = engine.assemble_request(&features, &caps, &[], &[], false);
    assert_eq!((&held.system_layers, &held.tools_schema), (&layers, &schema));

    let state = serde_json::to_value(engine.state()).unwrap();
    assert!(state["legacy_prompt_prefix"].is_array(), "older releases read the state under this name");
    let mut restarted =
        TowerEngine::from_snapshot(ContextAssemblyConfig::default(), serde_json::from_value(state).unwrap());
    assert_eq!(restarted.assemble_request(&features, &caps, &[], &[], false).prefix_blob, held.prefix_blob);

    restarted.state_mut().epoch_no += 1;
    let next = restarted.assemble_request(&features, &caps, &[], &[], false);
    assert_eq!((next.system_layers, next.tools_schema), (fresh.system_layers, fresh.tools_schema));
}
