//! The accounts in the credential store of the system.

use crate::chatgpt::keyring::FastMode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use super::super::auth::{AuthError, AuthManager, TokenSet};
use super::super::keyring::{AccountIndex, AccountRecord, AccountVault, TokenKeyring, CURRENT_SLOT};
use super::super::native;
use super::accounts::{Account, Accounts};
use super::ChatGptSession;

impl ChatGptSession {
    pub(super) fn account(&self, t: &TokenSet, mut record: AccountRecord) -> Result<Account, AuthError> {
        if t.issuer != native::ISSUER {
            return Err(AuthError::IdentityMismatch);
        }
        let auth = Arc::new(AuthManager::new(
            true,
            native::ISSUER.into(),
            t.account_id.clone(),
            self.storage.slot(&record.slot)?,
            self.oauth.clone(),
        )?);
        record.plan_type = t.plan_type.clone().or(record.plan_type);
        record.workspace_id = t.workspace_id.clone().or(record.workspace_id).or_else(|| Some(t.account_id.clone()));
        record.workspace_name = t.workspace_name.clone().or(record.workspace_name);
        Ok(Account {
            record,
            account_id: t.account_id.clone(),
            user_id: t.chatgpt_account_user_id.clone(),
            auth,
            quota: Default::default(),
            usage_attempt: Default::default(),
            usage_refresh_in_flight: Default::default(),
            usage_refresh_notify: Arc::new(tokio::sync::Notify::new()),
            needs_login: Default::default(),
            unreadable: false,
            credits_denied_until: Default::default(),
        })
    }

    /// Stands in for an account whose stored login cannot be read. The record stays in the
    /// index and the credential is left alone; any use reports that a login is required.
    pub(super) fn unreadable(&self, record: AccountRecord) -> Result<Account, AuthError> {
        struct NoLogin;
        impl TokenKeyring for NoLogin {
            fn load(&self) -> Result<Option<TokenSet>, AuthError> {
                Ok(None)
            }
            fn store(&self, _: &TokenSet) -> Result<(), AuthError> {
                Err(AuthError::KeyringUnavailable)
            }
        }
        let account_id = record.key.clone();
        let auth =
            AuthManager::new(true, native::ISSUER.into(), account_id.clone(), Arc::new(NoLogin), self.oauth.clone())?;
        Ok(Account {
            record,
            account_id,
            user_id: None,
            auth: Arc::new(auth),
            quota: Default::default(),
            usage_attempt: Default::default(),
            usage_refresh_in_flight: Default::default(),
            usage_refresh_notify: Arc::new(tokio::sync::Notify::new()),
            needs_login: Arc::new(AtomicBool::new(true)),
            unreadable: true,
            credits_denied_until: Default::default(),
        })
    }

    pub(super) fn record(t: &TokenSet, slot: String, added_at_ms: Option<i64>) -> AccountRecord {
        AccountRecord {
            key: Self::key(t),
            slot,
            added_at_ms,
            cooldown: None,
            email: t.email.clone(),
            display_name: t.display_name.clone(),
            plan_type: t.plan_type.clone(),
            workspace_id: t.workspace_id.clone().or_else(|| Some(t.account_id.clone())),
            workspace_name: t.workspace_name.clone(),
        }
    }

    pub(super) async fn store_index_async(&self, index: AccountIndex) -> Result<(), AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.store_index(&index))
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    pub(super) async fn slot_load_async(&self, slot_name: String) -> Result<Option<TokenSet>, AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.slot(&slot_name)?.load())
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    pub(super) async fn slot_store_async(&self, slot_name: String, tokens: TokenSet) -> Result<(), AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.slot(&slot_name)?.store(&tokens))
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    pub(super) async fn slot_delete_async(&self, slot_name: String) -> Result<(), AuthError> {
        let storage = Arc::clone(&self.storage);
        tokio::task::spawn_blocking(move || storage.slot(&slot_name)?.delete())
            .await
            .map_err(|_| AuthError::KeyringUnavailable)?
    }

    fn load_vault_blocking(
        storage: &dyn AccountVault,
    ) -> Result<Option<(bool, FastMode, Option<String>, Vec<(Option<TokenSet>, AccountRecord)>)>, AuthError> {
        if let Some(index) = storage.load_index()? {
            let mut entries = Vec::with_capacity(index.accounts.len());
            for record in index.accounts {
                let read = || storage.slot(&record.slot)?.load();
                // Another process may replace a login while it is read, so read it once more.
                // One that stays unreadable must not take the other accounts down with it.
                match read().or_else(|_| read()) {
                    Ok(Some(mut tokens)) => {
                        native::recover_identity(&mut tokens);
                        entries.push((Some(tokens), record));
                    }
                    Ok(None) => {}
                    Err(_) => entries.push((None, record)),
                }
            }
            Ok(Some((index.auto_rotate, index.fast_mode, index.active, entries)))
        } else if let Some(mut tokens) = storage.slot(CURRENT_SLOT)?.load()? {
            native::recover_identity(&mut tokens);
            let record = Self::record(&tokens, CURRENT_SLOT.into(), None);
            let active = Some(record.key.clone());
            Ok(Some((false, FastMode::default(), active, vec![(Some(tokens), record)])))
        } else {
            Ok(None)
        }
    }

    fn commit_loaded_vault(
        &self,
        loaded_from_vault: Option<(bool, FastMode, Option<String>, Vec<(Option<TokenSet>, AccountRecord)>)>,
    ) -> Result<(), AuthError> {
        let mut accounts = Accounts::default();
        if let Some((auto_rotate, fast_mode, active, entries)) = loaded_from_vault {
            accounts.auto_rotate = auto_rotate;
            accounts.fast_mode = fast_mode;
            for (tokens, record) in entries {
                let account = match tokens.and_then(|t| self.account(&t, record.clone()).ok()) {
                    Some(account) => account,
                    None => {
                        eprintln!("[chatgpt] The login of an account cannot be read; it must log in again. The other accounts still work");
                        self.unreadable(record)?
                    }
                };
                accounts.entries.push(account);
            }
            accounts.active = active
                .filter(|key| accounts.entries.iter().any(|a| &a.record.key == key))
                .or_else(|| accounts.entries.first().map(|a| a.record.key.clone()));
        }
        {
            let mut guard = self.accounts.lock().unwrap();
            if self.loaded.load(Ordering::Acquire) {
                return Ok(());
            }
            // Preserve runtime-only switches configured before lazy vault load.
            accounts.credits_fallback = guard.credits_fallback;
            *guard = accounts;
            self.loaded.store(true, Ordering::Release);
        }
        Ok(())
    }

    // Called with operation held. A pre-index installation stays in its original slot.
    pub(super) async fn load(&self) -> Result<(), AuthError> {
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let storage = Arc::clone(&self.storage);
        let loaded_from_vault = tokio::task::spawn_blocking(move || Self::load_vault_blocking(&*storage))
            .await
            .map_err(|_| AuthError::KeyringUnavailable)??;
        self.commit_loaded_vault(loaded_from_vault)
    }

    /// Synchronous fallback used by `SessionProvider::prepare` if a turn fires immediately
    /// after cold startup or hot-switch before async catalog checks have finished loading
    /// the local account vault.
    pub(super) fn ensure_loaded_sync(&self) -> Result<(), AuthError> {
        if self.loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let loaded_from_vault = Self::load_vault_blocking(&*self.storage)?;
        self.commit_loaded_vault(loaded_from_vault)
    }
}
