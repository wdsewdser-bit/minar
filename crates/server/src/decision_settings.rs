//! Shared decision backend settings. Persist only a key reference or Windows DPAPI ciphertext.
use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};
use harness_providers::decision::{DecisionConfig, protect_key};
use serde_json::{json,Value};
impl ProviderRegistry {
    pub fn configure_decision(&self, config:DecisionConfig) {
        self.decision.configure(config);
        let dispatcher=self.dispatcher.clone();
        self.decision.set_audit_sink(std::sync::Arc::new(move |audit| {
            let sid=audit.session_id.clone().unwrap_or_else(||"global".into());
            crate::runtime_bridge::append_observed_event(&dispatcher,&sid,"decision.completed",None,serde_json::to_value(audit).expect("decision audit"),None,crate::auth::now_ms());
        }));
    }
    pub fn decision_get(&self)->Value {self.decision.public_state()}
    pub fn decision_key_delete(&self,device:&Device,params:Value)->Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let id=params["key_id"].as_str().ok_or_else(Error::invalid)?;
        if let Some(name)=id.strip_prefix("env:") {
            let prefix=self.decision.config().api_key_env;
            if !(name==prefix || (1..=32).any(|i|name==format!("{prefix}_{i}"))) {return Err(Error::invalid());}
            harness_providers::catalog::delete_user_key(name).map_err(|_|Error::rpc(-32000,"KEY_DELETE_FAILED"))?;
            self.decision.configure(self.decision.stored_config());
            return Ok(self.decision_get());
        }
        self.decision_set(device,json!({"config":{},"delete_saved_key_id":id}))
    }
    pub fn decision_set(&self,device:&Device,params:Value)->Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let current=self.decision.stored_config();
        let mut saved=serde_json::to_value(&current)?;
        let patch=params["config"].as_object().ok_or_else(Error::invalid)?;
        let has_mode = patch.contains_key("prefetch_mode");
        let has_locate = patch.contains_key("prefetch_locate");
        for (key,value) in patch {
            if !matches!(key.as_str(),"api_key_env"|"prefetch_backend"|"prefetch_threshold"|"relevance_threshold"|"max_files"|"timeout_ms"|"prefetch_locate"|"prefetch_mode"|"prefetch_subagent_timeout_ms"|"prefetch_next"|"auto_tier"|"auto_tier_mode"|"auto_tier_shadow"|"tier_upgrade_threshold"|"tier_downgrade_threshold"|"tier_slump_protection_turns"|"tier_downgrade_confirmations"|"early_stop"|"early_stop_threshold"|"early_stop_timeout_ms"|"prefetch_cost_gate"|"prefetch_prices"){return Err(Error::invalid());}
            saved[key]=value.clone();
        }
        let mut config:DecisionConfig=serde_json::from_value(saved)?;
        if has_mode && matches!(config.prefetch_mode.as_str(), "local" | "low") {
            config.prefetch_locate = config.prefetch_mode.clone();
        } else if has_locate && !has_mode {
            config.prefetch_mode = config.prefetch_locate.clone();
        }
        if params["clear_key"].as_bool()==Some(true) || config.api_key_env!=current.api_key_env {config.api_keys_encrypted.clear();}
        if let Some(key)=params.get("api_key").and_then(Value::as_str).filter(|k|!k.is_empty()) {
            if key.len()>4096 {return Err(Error::invalid());}
            let keys:Vec<_>=key.lines().map(str::trim).filter(|s|!s.is_empty()).collect();
            if keys.len()>32{return Err(Error::invalid());}
            config.api_keys_encrypted=keys.into_iter().map(|key|protect_key(key,true).map_err(|_|Error::rpc(-32000,"密钥加密存储不可用，请使用环境变量引用"))).collect::<Result<Vec<_>>>()?;
        }
        if let Some(id)=params["delete_saved_key_id"].as_str() {
            let before=config.api_keys_encrypted.len();
            config.api_keys_encrypted.retain(|cipher|format!("saved:{}",blake3::hash(cipher.as_bytes()).to_hex())!=id);
            if config.api_keys_encrypted.len()==before {return Err(Error::not_found());}
        }
        if !config.valid(){return Err(Error::invalid());}
        {
            let _save=self.catalog.save_lock.lock().expect("config save");
            let path=self.catalog.path.lock().expect("config path").clone().ok_or_else(Error::internal)?;
            let original=if path.is_file(){Some(std::fs::read(&path).map_err(|_|Error::internal())?)}else{None};
            let mut value:Value=if let Some(bytes)=&original{serde_json::from_slice(bytes)?}else{json!({"schema_version":20})};
            if let Some(bytes)=&original {
                let backup=path.with_extension("json.bak-decision-settings");
                if !backup.exists(){std::fs::write(&backup,bytes).map_err(|_|Error::internal())?;}
            }
            value["schema_version"]=json!(value["schema_version"].as_u64().unwrap_or(20).max(20));
            value["decision_api"]=serde_json::to_value(&config)?;
            if let Some(parent)=path.parent(){std::fs::create_dir_all(parent).map_err(|_|Error::internal())?;}
            let tmp=path.with_extension("json.decision-tmp");
            std::fs::write(&tmp,serde_json::to_vec_pretty(&value)?).map_err(|_|Error::internal())?;
            std::fs::rename(&tmp,&path).map_err(|_|Error::internal())?;
            self.decision.configure(config);
        }
        Ok(self.decision_get())
    }
}
