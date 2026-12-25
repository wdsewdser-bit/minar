//! Built-in direct subscription provider. All credential actions require manage scope.
use crate::{
    auth::Device,
    runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService},
    Error, Result,
};
use harness_providers::chatgpt::native;
use serde_json::{json, Value};
use std::sync::Arc;
impl ProviderRegistry {
    // Populate the local route before asynchronous discovery. Saved explicit
    // models must not disappear from a restored session's router at startup.
    pub(crate) fn prime_chatgpt_route(&self) {
        let models = self.runtime_model_ids("chatgpt", "chatgpt", &[], &[]);
        self.register_chatgpt_route(false, models);
    }

    fn register_chatgpt_route(&self, logged_in: bool, models: Vec<String>) {
        let resolver = self.store().map(|s| {
            Arc::new(crate::image_resolver::StoreImageResolver(s)) as Arc<dyn harness_providers::ImageResolver>
        });
        self.register(ProviderEntry {
            id: "chatgpt".into(),
            kind: "chatgpt".into(),
            base_url: native::BASE_URL.into(),
            models,
            has_key: logged_in,
            provider: Some(self.chatgpt.provider(resolver)),
        });
    }

    /// Auto-rotation can happen inside the transport, independently of the
    /// account menu. A watch signal coalesces consecutive switches.
    pub(crate) fn watch_chatgpt_rotations(self: &Arc<Self>) {
        let mut changes = self.chatgpt.subscribe_rotations();
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            while changes.changed().await.is_ok() {
                let Some(active) = registry.upgrade() else {
                    break;
                };
                if let Some(mut state) = active.catalog.state_of("chatgpt") {
                    state["thinking_capabilities"] = json!({});
                    state["models_stale"] = json!(true);
                    active.catalog.set_chatgpt_state(state);
                }
                active.check_chatgpt().await;
            }
        });
    }

    pub async fn check_chatgpt(&self) -> Value {
        let status = self.chatgpt.status().await;
        let logged_in = status.as_ref().is_ok_and(|s| s["logged_in"] == true);
        let discovery = if logged_in { self.chatgpt.discover().await } else { Err(AuthError::LoginRequired) };
        use harness_providers::chatgpt::AuthError;
        if matches!(discovery, Err(AuthError::DiscoverySuperseded)) {
            return self.catalog.state_of("chatgpt").unwrap_or_else(|| {
                json!({
                    "provider_id": "chatgpt", "conversation_status": "checking", "available": false
                })
            });
        }
        let models = self.chatgpt.models();
        let stale = logged_in
            && !models.is_empty()
            && matches!(discovery, Err(AuthError::Temporary | AuthError::KeyringUnavailable));
        let available = logged_in && (discovery.is_ok() || stale);
        let reason = if stale {
            "The ChatGPT model catalogue cannot be read now; what was last confirmed for this account is used".into()
        } else if available {
            "Signed in to ChatGPT; the models come from the subscription".into()
        } else {
            discovery
                .err()
                .map(|e| e.to_string())
                .or_else(|| status.as_ref().err().map(|e| e.to_string()))
                .unwrap_or_else(|| "ChatGPT login required".into())
        };
        if !stale {
            self.register_chatgpt_route(logged_in, self.runtime_model_ids("chatgpt", "chatgpt", &[], &models));
        }
        let state = json!({"provider_id":"chatgpt","kind":"chatgpt","base_url":native::BASE_URL,"api_key_env":"","key_set":logged_in,"models":models,"available":available,"reason":reason,"models_source":"chatgpt:/codex/models","models_stale":stale,"checked_at_ms":self.clock.now_ms(),"subscription":true,"thinking_capabilities":self.chatgpt.thinking_capabilities()});
        self.catalog.set_chatgpt_state(state.clone());
        state
    }
}
impl RuntimeService {
    pub async fn chatgpt_command(&self, device: &Device, method: &str, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let session = &self.registry.chatgpt;
        let result = match method {
            "chatgpt.status" => session.status().await,
            "chatgpt.set_fast_mode" => {
                let mode = serde_json::from_value(params["mode"].clone()).map_err(|_| Error::invalid())?;
                match session.set_fast_mode(mode).await {
                    Ok(()) => session.status().await,
                    Err(error) => Err(error),
                }
            }
            "chatgpt.set_auto_rotate" => {
                let enabled = params["enabled"].as_bool().ok_or_else(Error::invalid)?;
                match session.set_auto_rotate(enabled).await {
                    Ok(()) => session.status().await,
                    Err(error) => Err(error),
                }
            }
            "chatgpt.login" | "chatgpt.add" => match params["method"].as_str().unwrap_or("browser") {
                "browser" => session.browser_begin(method == "chatgpt.add").await,
                "device" => session.device_begin(method == "chatgpt.add").await,
                _ => return Err(Error::invalid()),
            },
            "chatgpt.import" => session.import_codex().await.map(|_| json!({"imported":true})),
            "chatgpt.logout" => match session.logout().await {
                Ok(()) => session.status().await,
                Err(error) => Err(error),
            },
            "chatgpt.switch" | "chatgpt.delete" => {
                let key = params["key"].as_str().ok_or_else(Error::invalid)?;
                let changed = if method == "chatgpt.switch" {
                    session.switch_account(key).await
                } else {
                    session.delete_account(key).await
                };
                match changed {
                    Ok(()) => session.status().await,
                    Err(error) => Err(error),
                }
            }
            _ => return Err(Error::invalid()),
        }
        .map_err(|e| match e {
            harness_providers::chatgpt::AuthError::KeyringUnavailable => {
                Error::rpc(-32019, "CHATGPT_KEYRING_UNAVAILABLE")
            }
            harness_providers::chatgpt::AuthError::InvalidConfig => {
                Error::rpc(-32602, "CHATGPT_CALLBACK_PORT_BUSY_USE_DEVICE_LOGIN")
            }
            harness_providers::chatgpt::AuthError::InvalidTokens => Error::rpc(-32019, "CHATGPT_INVALID_CREDENTIALS"),
            harness_providers::chatgpt::AuthError::AccountNotFound => Error::rpc(-32602, "CHATGPT_ACCOUNT_NOT_FOUND"),
            _ => Error::rpc(-32019, "CHATGPT_LOGIN_FAILED"),
        })?;
        if method == "chatgpt.import"
            || method == "chatgpt.logout"
            || method == "chatgpt.switch"
            || method == "chatgpt.delete"
            || method == "chatgpt.status" && result["logged_in"] == true && self.registry.chatgpt.models().is_empty()
        {
            self.registry.check_chatgpt().await;
            self.refresh_catalog_sessions().await;
        }
        Ok(result)
    }
}
