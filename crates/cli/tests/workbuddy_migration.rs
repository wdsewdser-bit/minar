use harness_cli::config::AppConfig;
use serde_json::json;
#[test]
fn r2_schema17_restores_workbuddy_without_overwriting_custom_provider_settings() {
    for version in [16, 17] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut value = serde_json::to_value(AppConfig::default()).unwrap();
        value["schema_version"] = json!(version);
        value["providers"].as_array_mut().unwrap().retain(|p| p["id"] != "workbuddy");
        let command = value["providers"].as_array_mut().unwrap().iter_mut().find(|p| p["id"] == "command").unwrap();
        command["base_url"] = json!("http://custom:123/v1");
        command["kind"] = json!("responses");
        command["api_key_env"] = json!("CUSTOM_KEY");
        value["tiers"]["low"]["primary"] =
            json!({"provider_id":"command","model_id":"deepseek/deepseek-v4.1-flash","default_thinking":"off"});
        value["extra"] = json!("keep");
        std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
        let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
        let command = loaded.providers.iter().find(|p| p.id == "command").unwrap();
        assert_eq!(
            (&*command.base_url, &*command.kind, &*command.api_key_env),
            ("http://custom:123/v1", "responses", "CUSTOM_KEY")
        );
        assert!(loaded.providers.iter().any(|p| p.id == "workbuddy" && p.base_url == "http://127.0.0.1:8788/v1"));
        assert_eq!(loaded.tiers.low.primary.provider_id.as_str(), "workbuddy");
        assert!(path.with_file_name("config.json.bak-w16d-v18").is_file());
        let first = std::fs::read_to_string(&path).unwrap();
        AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(first, std::fs::read_to_string(&path).unwrap());
        assert_eq!(serde_json::from_str::<serde_json::Value>(&first).unwrap()["extra"], "keep");
    }
}
#[test]
fn r2_schema18_preserves_custom_workbuddy_and_custom_low() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut value = serde_json::to_value(AppConfig::default()).unwrap();
    value["schema_version"] = json!(17);
    value["providers"][0]["base_url"] = json!("http://custom:123/v1");
    value["tiers"]["low"]["primary"]["model_id"] = json!("custom-model");
    std::fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
    let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(loaded.providers[0].base_url, "http://custom:123/v1");
    assert_eq!(loaded.tiers.low.primary.model_id, "custom-model");
}

#[test]
fn e_schema19_normalizes_known_aliases_and_preserves_custom_claude_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut value = serde_json::to_value(AppConfig::default()).unwrap();
    value["schema_version"] = json!(18);
    let claude = value["providers"].as_array_mut().unwrap().iter_mut().find(|p| p["id"] == "claude-bridge").unwrap();
    claude["models"] = json!(["haiku", "claude/sonnet", "fable", "claude/my-custom-model"]);
    claude["base_url"] = json!("cli://custom-claude");
    claude["api_key_env"] = json!("CUSTOM_CLAUDE_KEY");
    value["tiers"]["high"]["primary"]["model_id"] = json!("opus");
    value["extra"] = json!("keep");
    std::fs::write(&path, value.to_string()).unwrap();
    let config = AppConfig::load(Some(&path), dir.path()).unwrap();
    let claude = config.providers.iter().find(|p| p.id == "claude-bridge").unwrap();
    assert_eq!(
        claude.models,
        vec!["claude-haiku-5-5", "claude-sonnet-5-5", "claude-fable-5-2", "claude/my-custom-model"]
    );
    assert_eq!(claude.base_url, "cli://custom-claude");
    assert_eq!(claude.api_key_env, "CUSTOM_CLAUDE_KEY");
    assert_eq!(config.tiers.high.primary.model_id, "claude-opus-5-5");
    assert!(path.with_file_name("config.json.bak-w16d-v19").is_file());
}
