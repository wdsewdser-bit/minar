use harness_types::features::{bridge_tool_definitions, tool_surface_for_features};
use harness_types::{HarnessFeatures, ToolSurfaceMode};
#[test]
fn bridge_browser_surface_uses_native_schema_and_honors_session_access() {
    let tools = bridge_tool_definitions(false, true, false, false, false);
    let browser = tools.iter().find(|t| t["name"] == "browser").unwrap();
    assert!(tools.iter().any(|t| t["name"] == "run_code"));
    assert!(!bridge_tool_definitions(true, true, false, true, false).iter().any(|t| t["name"] == "browser"));
    assert!(!bridge_tool_definitions(false, false, false, false, false).iter().any(|t| t["name"] == "browser"));
    assert!(browser["description"].as_str().unwrap().contains("untrusted DATA"));
    assert!(browser["parameters"]["properties"]["steps"]["items"]["properties"]["action"]["enum"]
        .as_array().unwrap().iter().any(|v| v == "show_window"));
}

#[test]
fn browser_surface_default_on_and_explicitly_disabled() {
    let mut f = HarnessFeatures::vanilla_classic();
    assert!(f.enable_browser);
    let schema = tool_surface_for_features(&f);
    assert!(schema["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "browser"));
    f.enable_browser = false;
    assert!(!tool_surface_for_features(&f)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "browser"));
    f.tool_surface_mode = ToolSurfaceMode::Compact2;
    assert_eq!(
        tool_surface_for_features(&f)["tools"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let mut old = serde_json::to_value(HarnessFeatures::default()).unwrap();
    old.as_object_mut().unwrap().remove("enable_browser");
    assert!(
        serde_json::from_value::<HarnessFeatures>(old)
            .unwrap()
            .enable_browser
    );
}
