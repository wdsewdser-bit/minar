//! The models an account may use.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde_json::{json, Value};

use super::super::auth::AuthError;
use super::super::{native, persistent};
use super::accounts::Account;
use super::ChatGptSession;

impl ChatGptSession {
    pub fn thinking_capabilities(&self) -> Value {
        let mut capabilities = json!(*self.model_capabilities.lock().unwrap());
        if self.native_persistent_available() {
            capabilities[persistent::MODEL]["native_persistent"] = json!(true);
            // Explicit protocol gate: older servers support session-only Persistent.
            capabilities[persistent::MODEL]["native_persistent_tier"] = json!(true);
        }
        capabilities
    }

    /// The verified native policy belongs to the current account, never a model-name guess.
    pub fn native_persistent_available(&self) -> bool {
        let Some(key) = self.current_account_key() else {
            return false;
        };
        self.persistent_policy.lock().unwrap().as_ref().is_some_and(|(owner, _)| owner == &key)
    }

    #[cfg(feature = "test-support")]
    pub fn set_test_persistent_policy(&self) {
        let key = self.current_account_key().expect("set test account first");
        *self.persistent_policy.lock().unwrap() =
            Some((key, persistent::Policy { budget_seconds: 86400, refresh_seconds: Some(43200) }));
    }

    pub fn models(&self) -> Vec<String> {
        self.models.lock().unwrap().clone()
    }

    pub async fn discover(&self) -> Result<Vec<String>, AuthError> {
        loop {
            let result = self.discover_with(Self::fetch_models).await;
            if let Err(ref error) = result {
                let account = self.active()?;
                if !account.needs_login.load(Ordering::Acquire)
                    || !matches!(error, AuthError::LoginRequired | AuthError::RefreshUncertain)
                    || !matches!(self.replacement_for(&account).await, Ok(Some(_)))
                {
                    return result;
                }
            } else {
                return result;
            }
        }
    }

    pub(super) async fn fetch_models(account: Account) -> Result<Value, AuthError> {
        let url = format!("{}/models?client_version={}", native::BASE_URL, native::CATALOG_VERSION);
        native::get_json(&account.auth, &url).await
    }

    pub(super) async fn discover_with<F, Fut>(&self, fetch: F) -> Result<Vec<String>, AuthError>
    where
        F: FnOnce(Account) -> Fut,
        Fut: std::future::Future<Output = Result<Value, AuthError>>,
    {
        // Capture identity under the operation lock, then release it for OAuth
        // and catalog I/O. Never publish a late response after a switch/relogin.
        let (account, epoch) = {
            let _op = self.operation.lock().await;
            self.load().await?;
            let account = self.active()?;
            (account, self.discovery_epoch.fetch_add(1, Ordering::AcqRel) + 1)
        };
        let result = fetch(account.clone()).await;
        let _op = self.operation.lock().await;
        if self.discovery_epoch.load(Ordering::Acquire) != epoch
            || !self.active().is_ok_and(|a| Arc::ptr_eq(&a.auth, &account.auth))
        {
            return Err(AuthError::DiscoverySuperseded);
        }
        let value = match result {
            Ok(value) => value,
            // A transport interruption is not a capability revocation. Preserve
            // only this account's previously confirmed policy; never infer one.
            Err(e @ (AuthError::Temporary | AuthError::KeyringUnavailable)) => return Err(e),
            Err(error) => {
                account.needs_login.store(true, Ordering::Release);
                self.clear_models();
                return Err(error);
            }
        };
        let catalog = value["models"].as_array().ok_or(AuthError::Temporary)?;
        self.apply_catalog(&account, catalog)
    }

    pub(super) fn apply_catalog(&self, account: &Account, catalog: &[Value]) -> Result<Vec<String>, AuthError> {
        let models = catalog
            .iter()
            .filter(|m| m["visibility"].as_str() != Some("hide"))
            .filter_map(|m| m["slug"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if models.is_empty() {
            self.clear_models();
            return Err(AuthError::InvalidTokens);
        }
        account.needs_login.store(false, Ordering::Release);
        *self.persistent_policy.lock().unwrap() =
            catalog.iter().find_map(persistent::Policy::from_model).map(|policy| (account.record.key.clone(), policy));
        let metadata = catalog
            .iter()
            .filter_map(|model| {
                let id = model["slug"].as_str()?;
                let levels = model["supported_reasoning_levels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v["effort"].as_str())
                    .filter(|s| *s != "persistent")
                    .map(|s| if s == "none" { "off" } else { s })
                    .collect::<Vec<_>>();
                let supports_vision =
                    model["input_modalities"].as_array().map(|a| a.iter().any(|v| v.as_str() == Some("image")));
                let display_name = model["display_name"].as_str().or_else(|| model["title"].as_str());
                // Codex fills `context_window` unless the user sets another one, up to `max_context_window`: 1M less the longest
                // answer. Here the user always sets one, so only the second is a limit.
                let context_window = ["max_context_window", "context_window", "max_context_tokens", "context_length"]
                    .iter()
                    .find_map(|key| model[key].as_u64().filter(|&tokens| tokens > 0));
                let max_output_tokens = model["max_output_tokens"].as_u64();
                let default_thinking =
                    model["default_reasoning_level"].as_str().map(|s| if s == "none" { "off" } else { s });
                Some((
                    id.to_owned(),
                    json!({
                        "supports_effort":!levels.is_empty(),
                        "effort_levels":levels,
                        "input_modalities":model["input_modalities"],
                        "supports_vision": supports_vision,
                        "display_name": display_name,
                        "context_window": context_window,
                        "max_output_tokens": max_output_tokens,
                        "default_thinking": default_thinking
                    }),
                ))
            })
            .collect();
        *self.model_capabilities.lock().unwrap() = metadata;
        *self.models.lock().unwrap() = models.clone();
        Ok(models)
    }

    pub(super) fn clear_models(&self) {
        self.discovery_epoch.fetch_add(1, Ordering::AcqRel);
        self.models.lock().unwrap().clear();
        self.model_capabilities.lock().unwrap().clear();
        *self.persistent_policy.lock().unwrap() = None;
    }
}
