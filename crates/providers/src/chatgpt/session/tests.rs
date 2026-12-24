mod accounts;
#[cfg(feature = "chatgpt-experimental")]
mod images;
#[cfg(feature = "chatgpt-experimental")]
mod provider;
#[cfg(feature = "chatgpt-experimental")]
mod rotation;
mod usage;

use std::sync::atomic::Ordering;

use harness_types::{PreparedRequest, ProviderError};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration};

use super::accounts::quota_now_ms;
use super::provider::{metering_account_ref, set_service_tier, PreparedBinding, SessionProvider};
use super::*;
use crate::chatgpt::adapter::{ChatGptConfig, ChatGptProvider};
use crate::chatgpt::auth::{self, AuthManager, OAuthTransport};
use crate::chatgpt::keyring::{AccountIndex, TokenKeyring, CURRENT_SLOT};
use crate::chatgpt::oauth::CodeExchange;
use crate::chatgpt::{native, TokenSet};
use crate::quota_reset::Cooldown;
use crate::{BoxFuture, ModelStream, RequestProvider};

#[derive(Default)]
struct Memory(Mutex<Option<TokenSet>>, std::sync::atomic::AtomicUsize);

impl TokenKeyring for Memory {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        if self.1.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_ok() {
            return Err(AuthError::KeyringUnavailable);
        }
        Ok(self.0.lock().unwrap().clone())
    }
    fn store(&self, t: &TokenSet) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = Some(t.clone());
        self.1.store(0, Ordering::SeqCst);
        Ok(())
    }
    fn delete(&self) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

#[derive(Default)]
struct MemoryVault {
    slots: Mutex<std::collections::BTreeMap<String, Arc<Memory>>>,
    index: Mutex<Option<AccountIndex>>,
}

impl MemoryVault {
    fn current(tokens: TokenSet) -> Arc<Self> {
        let vault = Arc::new(Self::default());
        vault.slot(CURRENT_SLOT).unwrap().store(&tokens).unwrap();
        vault
    }
    /// The next `reads` of this slot fail, until a new login is stored in it.
    fn fail_reads(&self, slot: &str, reads: usize) {
        self.slots.lock().unwrap().entry(slot.into()).or_default().1.store(reads, Ordering::SeqCst);
    }
}

impl AccountVault for MemoryVault {
    fn slot(&self, name: &str) -> Result<Arc<dyn TokenKeyring>, AuthError> {
        Ok(self.slots.lock().unwrap().entry(name.into()).or_default().clone())
    }
    fn load_index(&self) -> Result<Option<AccountIndex>, AuthError> {
        Ok(self.index.lock().unwrap().clone())
    }
    fn store_index(&self, index: &AccountIndex) -> Result<(), AuthError> {
        *self.index.lock().unwrap() = Some(index.clone());
        Ok(())
    }
}

fn tokens(account: &str) -> TokenSet {
    TokenSet {
        issuer: native::ISSUER.into(),
        account_id: account.into(),
        chatgpt_account_user_id: None,
        email: None,
        display_name: None,
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token: "synthetic-access".into(),
        refresh_token: "synthetic-refresh".into(),
        expires_at_secs: auth::unix_now() + 3600,
    }
}

/// A vault with these accounts; the first is active and in the original slot.
async fn saved(names: &[&str]) -> Arc<MemoryVault> {
    let vault = Arc::new(MemoryVault::default());
    let s = ChatGptSession { storage: vault.clone(), ..Default::default() };
    for name in names {
        s.install(tokens(name), true).await.unwrap();
    }
    vault
}
