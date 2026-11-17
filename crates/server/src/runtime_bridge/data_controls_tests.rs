use super::*;
use super::w11_review_tests::Fixture;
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
    let pending=f.service.provider_delete(&f.admin,json!({"provider_id":"test"})).await.unwrap();
    assert_eq!(pending["confirmation_required"],true);assert!(!pending["references"].as_array().unwrap().is_empty());
    let result=f.service.provider_delete(&f.admin,json!({"provider_id":"test","force":true})).await.unwrap();
    assert_eq!(result["deleted"],true);assert!(f.service.registry.get_provider("test").is_none());
    assert_eq!(f.service.tier_list().unwrap()["tiers"][0]["primary"]["selection_status"],"provider_deleted");
    assert_eq!(f.service.session_get(json!({"session_id":sid})).unwrap()["summary"]["selection_status"],"provider_deleted");
    let disk:Value=serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();assert_eq!(disk["providers"],json!([]));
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
