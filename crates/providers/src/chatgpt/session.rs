//! Local accounts, cancellable browser/device attempts, vault-only persistence.

mod accounts;
mod beside_chat;
mod catalog;
mod handoff;
mod images;
mod login;
mod manage;
mod provider;
mod rotation;
mod usage;
mod vault;
mod web;

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, OnceLock};

use accounts::{Account, Accounts};
use provider::PreparedAdapters;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::auth::AuthError;
use super::keyring::{AccountVault, OsAccountVault};
use super::native::NativeOAuth;
use super::{persistent, TokenSet};

pub use super::keyring::FastMode;
pub use handoff::{HotPersistentState, PersistentHandoff};
pub use images::{GeneratedImage, ImageRequest, MAX_REFERENCES};
pub use web::WebAnswer;

pub struct ChatGptSession {
    accounts: Mutex<Accounts>,
    #[cfg(feature = "test-support")]
    test_account: Mutex<Option<String>>,
    #[cfg(feature = "test-support")]
    test_quota_alternate: AtomicBool,
    loaded: AtomicBool,
    discovery_epoch: AtomicU64,
    rotations: tokio::sync::watch::Sender<()>,
    storage: Arc<dyn AccountVault>,
    operation: tokio::sync::Mutex<()>,
    pending: Mutex<Option<CancellationToken>>,
    login_state: Mutex<String>,
    models: Mutex<Vec<String>>,
    model_capabilities: Mutex<std::collections::BTreeMap<String, Value>>,
    persistent_policy: Mutex<Option<(String, persistent::Policy)>>,
    persistent_runs: Mutex<std::collections::HashMap<String, (String, chrono::DateTime<chrono::Utc>)>>,
    prepared: Arc<Mutex<PreparedAdapters>>,
    #[cfg(feature = "test-support")]
    test_quota: Arc<Mutex<super::quota::QuotaSnapshot>>,
    stream_client: OnceLock<reqwest::Client>,
    sockets: Arc<super::socket::Sockets>,
    /// Account key -> when its image quota is back. Images are metered separately from chat.
    image_cooldowns: Mutex<std::collections::HashMap<String, i64>>,
    web_cooldowns: Mutex<std::collections::HashMap<String, i64>>,
    oauth: Arc<NativeOAuth>,
    #[cfg(test)]
    transport: Option<Arc<dyn crate::HttpTransport>>,
}

impl Default for ChatGptSession {
    fn default() -> Self {
        Self {
            accounts: Default::default(),
            #[cfg(feature = "test-support")]
            test_account: Mutex::new(None),
            #[cfg(feature = "test-support")]
            test_quota_alternate: AtomicBool::new(false),
            loaded: AtomicBool::new(false),
            discovery_epoch: AtomicU64::new(0),
            rotations: tokio::sync::watch::channel(()).0,
            storage: Arc::new(OsAccountVault),
            operation: tokio::sync::Mutex::new(()),
            pending: Mutex::new(None),
            login_state: Mutex::new("idle".into()),
            models: Mutex::new(vec![]),
            model_capabilities: Default::default(),
            persistent_policy: Default::default(),
            persistent_runs: Default::default(),
            prepared: Default::default(),
            #[cfg(feature = "test-support")]
            test_quota: Default::default(),
            stream_client: OnceLock::new(),
            sockets: Default::default(),
            image_cooldowns: Default::default(),
            web_cooldowns: Default::default(),
            oauth: Arc::new(NativeOAuth::default()),
            #[cfg(test)]
            transport: None,
        }
    }
}

impl ChatGptSession {
    fn key(t: &TokenSet) -> String {
        let mut hash = blake3::Hasher::new();
        hash.update(t.account_id.as_bytes());
        hash.update(b"\0");
        if let Some(user) = &t.chatgpt_account_user_id {
            hash.update(user.as_bytes());
        }
        hash.finalize().to_hex().to_string()
    }

    fn active(&self) -> Result<Account, AuthError> {
        self.accounts.lock().unwrap().active().cloned().ok_or(AuthError::LoginRequired)
    }

    #[cfg(test)]
    fn auth(&self) -> Result<Arc<super::auth::AuthManager>, AuthError> {
        self.active().map(|account| account.auth)
    }

    /// Local account identity for scoping durable subscription work. Never sent to UI.
    pub fn current_account_id(&self) -> Option<String> {
        #[cfg(feature = "test-support")]
        if let Some(id) = self.test_account.lock().unwrap().clone() {
            return Some(id);
        }
        self.active().ok().map(|account| account.user_id.unwrap_or(account.account_id))
    }

    pub fn current_account_key(&self) -> Option<String> {
        #[cfg(feature = "test-support")]
        if let Some(id) = self.test_account.lock().unwrap().as_deref() {
            return Some(blake3::hash(id.as_bytes()).to_hex().to_string());
        }
        self.active().ok().map(|account| account.record.key)
    }
}

#[cfg(test)]
mod tests;
