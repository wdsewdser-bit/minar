use harness_types::features::tool_surface_for_features;
use harness_types::{HarnessFeatures, ToolSurfaceMode};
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
        2
    );
    let mut old = serde_json::to_value(HarnessFeatures::default()).unwrap();
    old.as_object_mut().unwrap().remove("enable_browser");
    assert!(
        serde_json::from_value::<HarnessFeatures>(old)
            .unwrap()
            .enable_browser
    );
}
