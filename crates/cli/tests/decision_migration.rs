use harness_cli::config::AppConfig;
use serde_json::{json, Value};
#[test]
fn decision_v20_migration_backs_up_once_preserves_user_bindings_and_defaults_to_low() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut value = serde_json::to_value(AppConfig::default()).unwrap();
    value["schema_version"] = json!(19);
    value.as_object_mut().unwrap().remove("decision_api");
    value["tiers"]["med"]["primary"]["model_id"] = json!("user-med-model");
    value["custom"] = json!("preserve");
    let original = value.to_string();
    std::fs::write(&path, &original).unwrap();
    let config = AppConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(config.decision_api.prefetch_backend, "low");
    assert_eq!(config.decision_api.api_key_env, "GEMINI_API_KEY");
    assert_eq!(config.tiers.med.primary.model_id, "user-med-model");
    assert_eq!(std::fs::read_to_string(path.with_file_name("config.json.bak-decision-v20")).unwrap(), original);
    let first = std::fs::read_to_string(&path).unwrap();
    let migrated: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(migrated["schema_version"], 20);
    assert_eq!(migrated["custom"], "preserve");
    AppConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
}
