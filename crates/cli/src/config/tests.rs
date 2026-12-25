use super::*;
use serde_json::{json, Value};
use std::fs;

/// A config file of schema `version` as an older release wrote it.
fn old_file(version: u64, change: impl FnOnce(&mut Value)) -> (tempfile::TempDir, PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut value = serde_json::to_value(AppConfig::default()).unwrap();
    value["schema_version"] = json!(version);
    change(&mut value);
    let text = value.to_string();
    fs::write(&path, &text).unwrap();
    (dir, path, text)
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn a_new_installation_knows_only_public_services_and_no_key() {
    let config = AppConfig::default();
    let addresses: Vec<_> = config.providers.iter().map(|p| (p.id.as_str(), p.base_url.as_str())).collect();
    assert_eq!(
        addresses,
        [
            ("claude-bridge", "cli://claude"),
            ("agy", "cli://agy"),
            ("anthropic", "https://api.anthropic.com"),
            ("openai", "https://api.openai.com/v1"),
            ("deepseek", "https://api.deepseek.com"),
        ]
    );
    assert!(config.providers.iter().all(|p| !p.models.is_empty()));
}

#[test]
fn every_default_tier_names_a_model_of_a_default_provider() {
    let config = AppConfig::default();
    assert_eq!(config.tiers.low.primary.model_id, "claude-haiku-5-5");
    assert_eq!(config.tiers.high.primary.model_id, "claude-opus-5-5");
    assert_eq!(config.tiers.xhigh.primary.default_thinking, ThinkingLevel::XHigh);
    for binding in config.to_tier_bindings() {
        assert_eq!(binding.primary.provider_id.as_str(), "claude-bridge");
        for target in std::iter::once(binding.primary).chain(binding.fallback) {
            let provider = config.providers.iter().find(|p| p.id == target.provider_id.as_str()).unwrap();
            assert!(
                provider.models.contains(&target.model_id)
                    || provider.kind == "agy" && provider.models.iter().any(|m| m.starts_with(&target.model_id))
            );
        }
    }
}

/// Otherwise an update would read the replaced default as an edit of the user.
#[test]
fn a_tier_default_that_was_replaced_is_still_known() {
    let shipped = AppConfig::builtin_tier_bindings();
    assert_eq!((shipped[0].tier, shipped[0].primary.provider_id.as_str()), (Tier::Low, "workbuddy"));
    assert_eq!(shipped[1..], AppConfig::default().to_tier_bindings());
}

#[test]
fn a_new_config_file_is_current_and_reads_back_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("home").join("config.json");
    AppConfig::default().create(&path).unwrap();
    let written = fs::read_to_string(&path).unwrap();
    assert_eq!(read_json(&path)["schema_version"], AppConfig::CURRENT_SCHEMA_VERSION);
    let loaded = AppConfig::load(None, path.parent().unwrap()).unwrap();
    assert_eq!(serde_json::to_value(loaded).unwrap(), serde_json::to_value(AppConfig::default()).unwrap());
    assert_eq!(fs::read_to_string(&path).unwrap(), written, "a current file is not rewritten");
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "and gets no backup");
}

/// The settings page creates the file when it is gone, only with what it saved and without a version.
#[test]
fn a_file_without_a_version_is_completed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let own = json!({"id":"own","kind":"responses","base_url":"http://127.0.0.1:8788/v1","api_key_env":"OWN_KEY","models":["m1"]});
    fs::write(&path, json!({ "providers": [own] }).to_string()).unwrap();
    let config = AppConfig::load(None, dir.path()).unwrap();
    assert_eq!(config.providers[0].id, "own");
    assert_eq!(config.to_tier_bindings(), AppConfig::default().to_tier_bindings());
    assert_eq!(read_json(&path)["schema_version"], AppConfig::CURRENT_SCHEMA_VERSION);
}

#[test]
fn a_config_file_that_cannot_be_read_is_named_in_the_error() {
    let (dir, path, _) = old_file(20, |_| {});
    for (text, reason) in
        [("not-json", "expected"), ("[]", "must be an object"), ("{\"schema_version\":20}", "missing field")]
    {
        fs::write(&path, text).unwrap();
        let error = AppConfig::load(None, dir.path()).unwrap_err().to_string();
        assert!(error.contains("config.json: ") && error.contains(reason), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }
}

#[test]
fn an_update_keeps_the_old_file_once_and_every_setting_of_the_user() {
    let custom = json!({"id":"own","kind":"responses","base_url":"http://127.0.0.1:8788/v1","api_key_env":"OWN_KEY","models":["m1"]});
    for version in [0, 16, 17, 18, 19] {
        let (dir, path, old) = old_file(version, |value| {
            value["lan"] = json!({"enabled":true,"addresses":["10.0.0.2"]});
            value["other"] = json!({"keep":true});
            value["providers"] = json!([custom]);
            value["tiers"]["low"]["primary"] = json!({"provider_id":"own","model_id":"m1","default_thinking":"off"});
            value["tiers"]["high"]["fallback"] = value["tiers"]["low"]["primary"].clone();
            value.as_object_mut().unwrap().remove("agy_context_windows");
        });
        let config = AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(serde_json::to_value(&config.providers[0]).unwrap()["base_url"], custom["base_url"]);
        assert_eq!(config.providers.len() > 1, version < 17, "schema {version}");
        assert_eq!(config.tiers.low.primary.provider_id, "own");
        assert!(config.tiers.low.fallback.is_none());
        assert_eq!(config.tiers.high.fallback.unwrap().model_id, "m1");
        let saved = read_json(&path);
        assert_eq!(saved["schema_version"], AppConfig::CURRENT_SCHEMA_VERSION);
        assert_eq!((&saved["other"]["keep"], &saved["lan"]["addresses"][0]), (&json!(true), &json!("10.0.0.2")));
        let first = fs::read_to_string(&path).unwrap();
        AppConfig::load(Some(&path), dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), first, "an update runs once");
        let backup = path.with_file_name(format!("config.json.bak-schema-{version}"));
        assert_eq!(fs::read_to_string(backup).unwrap(), old);
    }
}

#[test]
fn a_file_from_before_the_tiers_gets_the_missing_ones() {
    let (dir, path, _) = old_file(16, |value| {
        value["tiers"].as_object_mut().unwrap().remove("med");
        value["tiers"]["low"]["primary"]["model_id"] = json!("gpt-5");
    });
    let config = AppConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(config.tiers.low.primary.model_id, "gpt-5");
    assert_eq!(config.tiers.med.fallback.unwrap().default_thinking, ThinkingLevel::High);
}

#[test]
fn short_claude_names_become_full_ones_and_custom_models_stay() {
    let (dir, path, _) = old_file(18, |value| {
        let claude = &mut value["providers"][0];
        claude["models"] = json!(["haiku", "claude/sonnet", "fable", "claude/my-custom-model"]);
        claude["base_url"] = json!("cli://custom-claude");
        claude["api_key_env"] = json!("CUSTOM_CLAUDE_KEY");
        value["tiers"]["high"]["primary"]["model_id"] = json!("opus");
        value["tiers"]["med"]["primary"]["model_id"] = json!("haiku");
    });
    let config = AppConfig::load(Some(&path), dir.path()).unwrap();
    let claude = &config.providers[0];
    assert_eq!(claude.models, ["claude-haiku-5-5", "claude-sonnet-5-5", "claude-fable-5-2", "claude/my-custom-model"]);
    assert_eq!((&*claude.base_url, &*claude.api_key_env), ("cli://custom-claude", "CUSTOM_CLAUDE_KEY"));
    assert_eq!(config.tiers.high.primary.model_id, "claude-opus-5-5");
    assert_eq!(config.tiers.med.primary.model_id, "claude-haiku-5-5");
}

#[test]
fn a_file_from_before_the_decision_model_gets_its_defaults() {
    let (dir, path, _) = old_file(19, |value| {
        value.as_object_mut().unwrap().remove("decision_api");
        value["tiers"]["med"]["primary"]["model_id"] = json!("user-med-model");
    });
    let config = AppConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(config.decision_api.prefetch_backend, "low");
    assert_eq!(config.decision_api.api_key_env, "GEMINI_API_KEY");
    assert_eq!(config.tiers.med.primary.model_id, "user-med-model");
}

#[test]
fn saving_the_lan_addresses_keeps_every_other_setting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut value = serde_json::to_value(AppConfig::default()).unwrap();
    value["future_field"] = json!({"keep":true});
    fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
    AppConfig::save_lan(&path, &["10.0.0.2".parse().unwrap()]).unwrap();
    let loaded = AppConfig::load(Some(&path), dir.path()).unwrap();
    assert_eq!(resolve_lan_addresses(&loaded.lan, false, &[]).unwrap(), vec!["10.0.0.2".parse::<Ipv4Addr>().unwrap()]);
    let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["future_field"], value["future_field"]);
    assert_eq!(saved["providers"], value["providers"]);
    fs::write(&path, "invalid JSON").unwrap();
    assert!(AppConfig::save_lan(&path, &[]).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "invalid JSON");
}

#[test]
fn the_lan_is_off_by_default() {
    let cfg = LanConfig::default();
    assert!(!cfg.enabled);
    assert!(resolve_lan_addresses(&cfg, false, &[]).unwrap().is_empty());
    assert!(AppConfig::default().lan.addresses.is_empty());
}

#[test]
fn given_addresses_keep_their_order_and_appear_once() {
    let cfg = LanConfig::default();
    assert_eq!(
        resolve_lan_addresses(&cfg, true, &["10.0.0.5".to_owned(), "192.168.1.6".to_owned(), "10.0.0.5".to_owned(),],)
            .unwrap(),
        vec![Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(192, 168, 1, 6)]
    );
    // The order of the config file is kept too, never sorted.
    let cfg = LanConfig { enabled: true, addresses: vec!["172.16.5.4".to_owned(), "192.168.1.6".to_owned()] };
    assert_eq!(
        resolve_lan_addresses(&cfg, false, &[]).unwrap(),
        vec![Ipv4Addr::new(172, 16, 5, 4), Ipv4Addr::new(192, 168, 1, 6)]
    );
}

#[test]
fn a_lan_address_must_be_private_and_not_loopback() {
    let cfg = LanConfig::default();
    for bad in ["127.0.0.1", "8.8.8.8", "0.0.0.0", "not-an-ip", "::1"] {
        assert!(resolve_lan_addresses(&cfg, true, &[bad.to_owned()]).is_err(), "{bad}");
    }
    let ips = resolve_lan_addresses(&cfg, true, &["192.168.1.6".into(), "192.168.1.6".into()]).unwrap();
    assert_eq!(ips, vec![Ipv4Addr::new(192, 168, 1, 6)]);
    // Addresses of the config file count only when the LAN is switched on.
    let disabled = LanConfig { enabled: false, addresses: vec!["10.0.0.5".into()] };
    assert!(resolve_lan_addresses(&disabled, false, &[]).unwrap().is_empty());
    let enabled = LanConfig { enabled: true, addresses: vec!["10.0.0.5".into()] };
    assert_eq!(resolve_lan_addresses(&enabled, false, &[]).unwrap(), vec![Ipv4Addr::new(10, 0, 0, 5)]);
}

/// The settings page builds a provider in the same way when it saves one.
#[test]
fn the_extra_fields_of_a_provider_in_the_file_reach_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let store = harness_store::Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
    let kinds = ["anthropic", "responses", "chat_completions", "deepseek"];
    let provider = |kind| {
        // Every system has this variable. Nothing is sent, so any text will do as the key.
        serde_json::from_value(json!({
            "id": kind, "kind": kind, "base_url": "https://api.example.com", "api_key_env": "PATH",
            "models": ["m"], "extra_body": {"service_tier": "flex"},
        }))
        .unwrap()
    };
    let config = AppConfig { providers: kinds.map(provider).to_vec(), ..AppConfig::default() };
    let registry = config.build_registry(Dispatcher::new(store).unwrap());
    for kind in kinds {
        let request = serde_json::from_value(json!({
            "session_id": "s", "run_id": "r", "step_id": "t", "provider_id": kind, "model_id": "m", "tier": "high",
            "thinking": "off", "quota_bucket_id": "", "system_layers": [], "messages": [], "tools_schema": [],
            "max_output_tokens": 1000,
        }))
        .unwrap();
        let provider = registry.get_provider(kind).unwrap().provider.expect(kind);
        assert_eq!(provider.prepare(request).unwrap().payload["service_tier"], "flex", "{kind}");
    }
}
