//! A ChatGPT login and a key ring that keeps it in memory.

use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};

use harness_providers::chatgpt::{AuthError, TokenKeyring, TokenSet};

/// The login of `account` at `issuer`, with the tokens `access-old` and `refresh-old`.
pub fn login(issuer: &str, account: &str, expires_at_secs: u64) -> TokenSet {
    TokenSet {
        issuer: issuer.into(),
        account_id: account.into(),
        chatgpt_account_user_id: None,
        email: None,
        display_name: None,
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token: "access-old".into(),
        refresh_token: "refresh-old".into(),
        expires_at_secs,
    }
}

/// While `fail` is set, it can neither be read nor written.
#[derive(Default)]
pub struct MemoryKeyring {
    pub tokens: Mutex<Option<TokenSet>>,
    pub writes: AtomicUsize,
    pub fail: AtomicBool,
}

pub fn memory_keyring(tokens: Option<TokenSet>) -> Arc<MemoryKeyring> {
    Arc::new(MemoryKeyring { tokens: Mutex::new(tokens), ..Default::default() })
}

impl MemoryKeyring {
    fn open(&self) -> Result<std::sync::MutexGuard<'_, Option<TokenSet>>, AuthError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(AuthError::KeyringUnavailable);
        }
        Ok(self.tokens.lock().unwrap())
    }
}

impl TokenKeyring for MemoryKeyring {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        Ok(self.open()?.clone())
    }
    fn store(&self, tokens: &TokenSet) -> Result<(), AuthError> {
        *self.open()? = Some(tokens.clone());
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn delete(&self) -> Result<(), AuthError> {
        *self.open()? = None;
        Ok(())
    }
}
