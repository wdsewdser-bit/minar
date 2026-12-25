//! The ChatGPT logins in the key store.
use super::auth::{AuthError, TokenSet};
use crate::key_store::{KeyStoreError, Slot};

pub trait TokenKeyring: Send + Sync + 'static {
    fn load(&self) -> Result<Option<TokenSet>, AuthError>;
    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError>;
    fn delete(&self) -> Result<(), AuthError> {
        Err(AuthError::KeyringUnavailable)
    }
}

pub(super) const CURRENT_SLOT: &str = "current";
const INDEX_SLOT: &str = "account-index";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct AccountRecord {
    pub key: String,
    pub slot: String,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub added_at_ms: Option<i64>,
    #[serde(default)]
    pub cooldown: Option<Cooldown>,
    #[serde(default)]
    pub plan_type: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(super) struct Cooldown {
    pub until: i64,
    pub estimated: bool,
    #[serde(default)]
    pub attempts: u8,
}

pub(super) fn rotation_default() -> bool {
    true
}

#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastMode {
    Off,
    #[default]
    TeamOnly,
    All,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct AccountIndex {
    pub accounts: Vec<AccountRecord>,
    pub active: Option<String>,
    #[serde(default = "rotation_default")]
    pub auto_rotate: bool,
    #[serde(default)]
    pub fast_mode: FastMode,
}

pub(super) trait AccountVault: Send + Sync {
    fn slot(&self, name: &str) -> Result<std::sync::Arc<dyn TokenKeyring>, AuthError>;
    fn load_index(&self) -> Result<Option<AccountIndex>, AuthError>;
    fn store_index(&self, index: &AccountIndex) -> Result<(), AuthError>;
}

impl From<KeyStoreError> for AuthError {
    fn from(error: KeyStoreError) -> Self {
        eprintln!("[chatgpt] a saved login is not available: {error}");
        Self::KeyringUnavailable
    }
}

/// The logins of the user of this computer.
pub(super) struct OsAccountVault;

impl AccountVault for OsAccountVault {
    fn slot(&self, name: &str) -> Result<std::sync::Arc<dyn TokenKeyring>, AuthError> {
        Ok(std::sync::Arc::new(OsTokenKeyring::new(name)?))
    }

    fn load_index(&self) -> Result<Option<AccountIndex>, AuthError> {
        Ok(Slot::new(INDEX_SLOT)?.load()?)
    }

    fn store_index(&self, index: &AccountIndex) -> Result<(), AuthError> {
        Ok(Slot::new(INDEX_SLOT)?.store(index)?)
    }
}

/// One saved login.
pub struct OsTokenKeyring(Slot);

impl OsTokenKeyring {
    pub fn new(account: &str) -> Result<Self, AuthError> {
        Ok(Self(Slot::new(account)?))
    }
}

impl TokenKeyring for OsTokenKeyring {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        Ok(self.0.load()?)
    }

    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError> {
        Ok(self.0.store(tokens)?)
    }

    fn delete(&self) -> Result<(), AuthError> {
        Ok(self.0.delete()?)
    }
}
