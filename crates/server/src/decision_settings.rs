//! Shared decision backend settings. Persist only a key reference or an encrypted key.
use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};
use harness_providers::{
    decision::{DecisionConfig, PrefetchAutoOffStatus},
    key_store::encrypt,
    user_env::{delete_key, DeleteKeyError},
};
use serde_json::{json, Value};
impl ProviderRegistry {
    pub fn configure_decision(&self, config: DecisionConfig) {
        self.decision.configure(config);
        let dispatcher = self.dispatcher.clone();
        self.decision.set_audit_sink(std::sync::Arc::new(move |audit| {
            let sid = audit.session_id.clone().unwrap_or_else(|| "global".into());
            crate::runtime_bridge::observe_event(
                &dispatcher,
                &sid,
                "decision.completed",
                None,
                serde_json::to_value(audit).expect("decision audit"),
                None,
                crate::auth::now_ms(),
            );
        }));
    }
    pub fn decision_get(&self) -> Value {
        self.decision.public_state()
    }
    pub fn decision_key_delete(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let id = params["key_id"].as_str().ok_or_else(Error::invalid)?;
        if let Some(name) = id.strip_prefix("env:") {
            let _save = self.catalog.save_lock.lock().expect("config save");
            let prefix = self.decision.stored_config().api_key_env;
            if !(name == prefix || (1..=32).any(|i| name == format!("{prefix}_{i}"))) {
                return Err(Error::invalid());
            }
            delete_key(name).map_err(|error| match error {
                DeleteKeyError::Inherited(_) => {
                    Error::rpc(-32000, "此密钥来自启动 Harness 时的环境变量，请在设置它的地方删除，再重新启动 Harness")
                }
                _ => Error::rpc(-32000, "KEY_DELETE_FAILED"),
            })?;
            self.decision.configure(self.decision.stored_config());
            return Ok(self.decision_get());
        }
        self.decision_set(device, json!({"config":{},"delete_saved_key_id":id}))
    }
    pub fn decision_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let _save = self.catalog.save_lock.lock().expect("config save");
        let current = self.decision.stored_config();
        let mut saved = serde_json::to_value(&current)?;
        let patch = params["config"].as_object().ok_or_else(Error::invalid)?;
        let has_mode = patch.contains_key("prefetch_mode");
        let has_locate = patch.contains_key("prefetch_locate");
        for (key, value) in patch {
            if !matches!(
                key.as_str(),
                "api_key_env"
                    | "prefetch_backend"
                    | "prefetch_threshold"
                    | "relevance_threshold"
                    | "max_files"
                    | "timeout_ms"
                    | "prefetch_locate"
                    | "prefetch_mode"
                    | "prefetch_subagent_timeout_ms"
                    | "prefetch_next"
                    | "auto_tier"
                    | "auto_tier_mode"
                    | "auto_tier_shadow"
                    | "tier_upgrade_threshold"
                    | "tier_downgrade_threshold"
                    | "tier_slump_protection_turns"
                    | "tier_downgrade_confirmations"
                    | "early_stop"
                    | "early_stop_threshold"
                    | "early_stop_timeout_ms"
                    | "prefetch_cost_gate"
                    | "prefetch_prices"
                    | "prefetch_auto_off_window"
            ) {
                return Err(Error::invalid());
            }
            saved[key] = value.clone();
        }
        let mut config: DecisionConfig = serde_json::from_value(saved)?;
        // The settings page sends every field on each save; only a changed backend is the user's own choice.
        if patch.contains_key("prefetch_backend") && config.prefetch_backend != current.prefetch_backend {
            config.prefetch_auto_off = None;
            if config.prefetch_backend == "gemini" {
                if let Some(store) = self.store() {
                    if let Ok(max_gseq) = store.read_with(|c| {
                        Ok(c.query_row("SELECT COALESCE(MAX(gseq), 0) FROM event", [], |r| r.get::<_, i64>(0))?)
                    }) {
                        config.prefetch_auto_off_since_gseq = max_gseq.max(0) as u64;
                    }
                }
            }
        }
        if has_mode && matches!(config.prefetch_mode.as_str(), "local" | "low") {
            config.prefetch_locate = config.prefetch_mode.clone();
        } else if has_locate && !has_mode {
            config.prefetch_mode = config.prefetch_locate.clone();
        }
        if params["clear_key"].as_bool() == Some(true) || config.api_key_env != current.api_key_env {
            config.api_keys_encrypted.clear();
        }
        if let Some(key) = params.get("api_key").and_then(Value::as_str).filter(|k| !k.is_empty()) {
            if key.len() > 4096 {
                return Err(Error::invalid());
            }
            let keys: Vec<_> = key.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
            if keys.len() > 32 {
                return Err(Error::invalid());
            }
            config.api_keys_encrypted = keys
                .into_iter()
                .map(|key| encrypt(key).map_err(|_| Error::rpc(-32000, "密钥加密存储不可用，请使用环境变量引用")))
                .collect::<Result<Vec<_>>>()?;
        }
        if let Some(id) = params["delete_saved_key_id"].as_str() {
            let before = config.api_keys_encrypted.len();
            config
                .api_keys_encrypted
                .retain(|cipher| format!("saved:{}", blake3::hash(cipher.as_bytes()).to_hex()) != id);
            if config.api_keys_encrypted.len() == before {
                return Err(Error::not_found());
            }
        }
        if !config.valid() {
            return Err(Error::invalid());
        }
        self.update_decision_file(true, |value| {
            value["decision_api"] = serde_json::to_value(&config)?;
            Ok(())
        })?;
        self.decision.configure(config);
        Ok(self.decision_get())
    }

    // Caller holds the shared config save lock from reading runtime settings through publication.
    fn update_decision_file(&self, backup: bool, update: impl FnOnce(&mut Value) -> Result<()>) -> Result<()> {
        fn read(path: &std::path::Path) -> Result<Option<Vec<u8>>> {
            match std::fs::read(path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(_) => Err(Error::internal()),
            }
        }
        let path = self.catalog.path.lock().expect("config path").clone().ok_or_else(Error::internal)?;
        let original = read(&path)?;
        let mut value: Value = match &original {
            Some(bytes) => serde_json::from_slice(bytes)?,
            None => json!({"schema_version":20}),
        };
        if !value.is_object() {
            return Err(Error::invalid());
        }
        if backup {
            if let Some(bytes) = &original {
                let backup = path.with_extension("json.bak-decision-settings");
                if !backup.exists() {
                    std::fs::write(&backup, bytes).map_err(|_| Error::internal())?;
                }
            }
        }
        value["schema_version"] = json!(value["schema_version"].as_u64().unwrap_or(20).max(20));
        update(&mut value)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| Error::internal())?;
        }
        let tmp = path.with_extension("json.decision-tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&value)?).map_err(|_| Error::internal())?;
        // Detect a concurrent external edit before replacement as well (external editors do not take the lock).
        match read(&path) {
            Ok(current) if current == original => {}
            Ok(_) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(Error::rpc(-32000, "CONFIG_CHANGED"));
            }
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
        }
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::internal());
        }
        Ok(())
    }

    /// 统计近 N 轮 prefetch.outcome 净收益；为负时自动将决策 API 分流降级为关闭（low），并写事件与持久化状态。
    pub fn check_prefetch_auto_off(&self, session_id: &str, input_id: Option<&str>) -> Option<PrefetchAutoOffStatus> {
        let current = self.decision.stored_config();
        if current.prefetch_backend != "gemini" || current.prefetch_auto_off_window == 0 {
            return None;
        }
        let store = self.store()?;
        let since_gseq = current.prefetch_auto_off_since_gseq as i64;
        let window = current.prefetch_auto_off_window as i64;
        let payloads: Vec<Value> = store
            .read_with(|c| {
                let mut q = c.prepare(
                    "SELECT payload_json FROM event WHERE type='prefetch.outcome' AND gseq>?1 ORDER BY gseq DESC LIMIT ?2",
                )?;
                let mut rows = q.query([since_gseq, window])?;
                let mut list = Vec::new();
                while let Some(r) = rows.next()? {
                    let raw: String = r.get(0)?;
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        list.push(v);
                    }
                }
                Ok(list)
            })
            .ok()?;
        let summary = crate::prefetch_outcome::summarize_recent_outcomes(&payloads);
        // 样本太少时一两轮未命中就会误关，至少攒够 min(窗口, 20) 轮再判断。
        let min_samples = current.prefetch_auto_off_window.min(20).max(1);
        if summary.samples < min_samples || summary.net >= 0 {
            return None;
        }
        let at_ms = self.clock.now_ms();
        let reason = format!(
            "近 {} 轮预取净收益为负（覆盖 {} / 重复 {} / 未命中 {}，净收益 {}），已自动关闭决策 API 分流",
            summary.samples, summary.covered, summary.redundant, summary.miss, summary.net
        );
        let status = PrefetchAutoOffStatus {
            active: true,
            window: current.prefetch_auto_off_window,
            samples: summary.samples,
            covered: summary.covered,
            redundant: summary.redundant,
            miss: summary.miss,
            net: summary.net,
            at_ms,
            reason: reason.clone(),
        };
        let persisted = {
            let _guard = self.catalog.save_lock.lock().expect("config save");
            let mut next = self.decision.stored_config();
            if next.prefetch_backend != "gemini"
                || next.prefetch_auto_off_window != current.prefetch_auto_off_window
                || next.prefetch_auto_off_since_gseq != current.prefetch_auto_off_since_gseq
            {
                return None;
            }
            next.prefetch_backend = "low".into();
            next.prefetch_auto_off = Some(status.clone());
            let saved = self.update_decision_file(false, |value| {
                if let Some(settings) = value.get_mut("decision_api") {
                    // A present but malformed decision section is not equivalent to an absent one.
                    let _: DecisionConfig = serde_json::from_value(settings.clone())?;
                    let settings = settings.as_object_mut().ok_or_else(Error::invalid)?;
                    if settings.get("prefetch_backend").is_some_and(|v| v != "gemini")
                        || settings
                            .get("prefetch_auto_off_window")
                            .is_some_and(|v| v.as_u64() != Some(current.prefetch_auto_off_window as u64))
                        || settings
                            .get("prefetch_auto_off_since_gseq")
                            .is_some_and(|v| v.as_u64() != Some(current.prefetch_auto_off_since_gseq))
                    {
                        return Err(Error::rpc(-32000, "CONFIG_CHANGED"));
                    }
                    settings.insert("prefetch_backend".into(), json!("low"));
                    settings.insert("prefetch_auto_off".into(), serde_json::to_value(&status)?);
                } else {
                    value["decision_api"] = serde_json::to_value(&next)?;
                }
                Ok(())
            });
            self.decision.configure(next);
            saved.is_ok()
        };
        crate::runtime_bridge::observe_event(
            &self.dispatcher,
            session_id,
            "prefetch.auto_off",
            None,
            json!({
                "input_id": input_id,
                "reason_code": "net_negative_auto_off",
                "persisted": persisted,
                "reason_label": "净收益为负，已自动关闭决策 API",
                "reason": reason,
                "window": status.window,
                "samples": status.samples,
                "covered": status.covered,
                "redundant": status.redundant,
                "miss": status.miss,
                "net": status.net,
                "at_ms": status.at_ms,
            }),
            None,
            at_ms,
        );
        Some(status)
    }
}
