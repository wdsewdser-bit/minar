//! Adding, choosing and removing accounts, and their settings.

use crate::chatgpt::keyring::FastMode;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use super::super::auth::{AuthError, TokenSet};
use super::super::keyring::CURRENT_SLOT;
use super::super::native;
use super::accounts::{quota_now_ms, Account};
use super::ChatGptSession;

impl ChatGptSession {
    pub async fn status(&self) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        self.request_usage();
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        let list: Vec<_> = accounts.entries.iter().map(|a| {
            let cooldown = a.cooldown(now);
            json!({
            "needs_login": a.needs_login.load(Ordering::Acquire),
            "key": a.record.key, "email": a.record.email, "display_name": a.record.display_name,
            "added_at_ms": a.record.added_at_ms, "active": Some(&a.record.key) == accounts.active.as_ref(),
            "plan_type": a.record.plan_type, "workspace_id": a.record.workspace_id, "workspace_name": a.record.workspace_name,
            "space_type": if a.is_team() { "team" } else if a.record.plan_type.is_some() { "personal" } else { "unknown" },
            "quota": *a.quota.lock().unwrap(),
            "cooldown_until": cooldown.map(|c| c.until),
            "cooldown_estimated": cooldown.is_some_and(|c| c.estimated),
            "using_credits": Self::on_credits(&accounts, a, now) && Some(&a.record.key) == accounts.active.as_ref(),
        })}).collect();
        Ok(
            json!({"logged_in": accounts.active.is_some(), "login_state": *self.login_state.lock().unwrap(), "models": self.models(), "accounts": list, "auto_rotate": accounts.auto_rotate, "fast_mode": accounts.fast_mode}),
        )
    }

    pub(super) async fn install_locked(&self, tokens: TokenSet) -> Result<(), AuthError> {
        self.install(tokens, false).await
    }

    // Legacy login/import replaces the active slot. Add never replaces an account.
    pub(super) async fn install(&self, tokens: TokenSet, add: bool) -> Result<(), AuthError> {
        self.load().await?;
        let (mut index, old) = {
            let accounts = self.accounts.lock().unwrap();
            let old = if add {
                // Signing in again to an account that needs it replaces that login in place.
                let key = Self::key(&tokens);
                accounts.entries.iter().find(|a| a.record.key == key && a.needs_login.load(Ordering::Acquire)).cloned()
            } else {
                accounts.active().cloned()
            };
            let duplicate = accounts.entries.iter().any(|a| {
                if old.as_ref().is_some_and(|old| old.record.key == a.record.key) {
                    return false;
                }
                a.account_id == tokens.account_id
                    && match (&a.user_id, &tokens.chatgpt_account_user_id) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    }
            });
            if duplicate {
                return Err(AuthError::DuplicateAccount);
            }
            (accounts.index(), old)
        };
        let slot = if index.accounts.is_empty() {
            CURRENT_SLOT.into()
        } else if let Some(old) = &old {
            if old.record.slot == CURRENT_SLOT || old.record.key == Self::key(&tokens) {
                old.record.slot.clone()
            } else {
                format!("acct-{}", Self::key(&tokens))
            }
        } else {
            format!("acct-{}", Self::key(&tokens))
        };
        let record = Self::record(&tokens, slot, Some(quota_now_ms()));
        let account = self.account(&tokens, record.clone())?;
        let position = old.as_ref().and_then(|old| index.accounts.iter().position(|a| a.key == old.record.key));
        if let Some(i) = position {
            index.accounts[i] = record;
        } else {
            index.accounts.push(record);
        }
        if !add || index.active.is_none() {
            index.active = Some(account.record.key.clone());
        }
        let slot_name = account.record.slot.clone();
        let replaces_slot = old.as_ref().is_some_and(|old| old.record.slot == account.record.slot);
        if replaces_slot {
            if let Some(old) = &old {
                old.auth.invalidate().await;
            }
        }
        self.slot_store_async(slot_name.clone(), tokens).await?;
        let index_len = index.accounts.len();
        let next_active = index.active.clone();
        if let Err(error) = self.store_index_async(index).await {
            if !replaces_slot {
                let _ = self.slot_delete_async(slot_name).await;
            }
            return Err(error);
        }
        if !replaces_slot {
            if let Some(old) = &old {
                old.auth.invalidate().await;
            }
        }
        {
            let mut accounts = self.accounts.lock().unwrap();
            if let Some(i) = position {
                accounts.entries[i] = account;
            } else {
                accounts.entries.push(account);
            }
            accounts.active = next_active;
        }
        if !add || index_len == 1 {
            self.clear_models();
        }
        if let Some(old) = old.filter(|_| !replaces_slot) {
            self.slot_delete_async(old.record.slot.clone()).await?;
        }
        Ok(())
    }

    /// Read the login of a marked account again. It stays marked if that fails.
    async fn reread(&self, key: &str) -> Result<(), AuthError> {
        let record = self
            .accounts
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|a| a.unreadable && a.record.key == key)
            .map(|a| a.record.clone());
        let Some(record) = record else {
            return Ok(());
        };
        let mut tokens = self.slot_load_async(record.slot.clone()).await?.ok_or(AuthError::LoginRequired)?;
        native::recover_identity(&mut tokens);
        let account = self.account(&tokens, record)?;
        if let Some(entry) = self.accounts.lock().unwrap().entries.iter_mut().find(|a| a.record.key == key) {
            *entry = account;
        }
        Ok(())
    }

    pub async fn switch_account(&self, key: &str) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        self.reread(key).await?;
        let (position, changed, index) = {
            let accounts = self.accounts.lock().unwrap();
            let position =
                accounts.entries.iter().position(|a| a.record.key == key).ok_or(AuthError::AccountNotFound)?;
            let changed = accounts.active.as_deref() != Some(key);
            if !changed && accounts.entries[position].record.cooldown.is_none() {
                return Ok(());
            }
            let mut index = accounts.index();
            index.active = Some(key.to_owned());
            index.accounts[position].cooldown = None;
            (position, changed, index)
        };
        let next_active = index.active.clone();
        self.store_index_async(index).await?;
        {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.active = next_active;
            accounts.entries[position].record.cooldown = None;
        }
        if changed {
            self.clear_models();
        }
        Ok(())
    }

    pub async fn set_fast_mode(&self, mode: FastMode) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let index = {
            let accounts = self.accounts.lock().unwrap();
            let mut index = accounts.index();
            index.fast_mode = mode;
            index
        };
        self.store_index_async(index).await?;
        self.accounts.lock().unwrap().fast_mode = mode;
        Ok(())
    }

    /// Whether requests of this account go out in the fast tier.
    pub(super) fn uses_fast_tier(&self, account: &Account) -> bool {
        match self.accounts.lock().unwrap().fast_mode {
            FastMode::Off => false,
            FastMode::TeamOnly => account.is_team(),
            FastMode::All => true,
        }
    }

    pub async fn delete_account(&self, key: &str) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        self.delete_locked(key).await
    }

    async fn delete_locked(&self, key: &str) -> Result<(), AuthError> {
        let (account, mut index) = {
            let accounts = self.accounts.lock().unwrap();
            let account =
                accounts.entries.iter().find(|a| a.record.key == key).cloned().ok_or(AuthError::AccountNotFound)?;
            (account, accounts.index())
        };
        index.accounts.retain(|a| a.key != key);
        let was_active = index.active.as_deref() == Some(key);
        if was_active {
            index.active = index.accounts.first().map(|a| a.key.clone());
        }
        let next_active = index.active.clone();
        self.store_index_async(index).await?;
        {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.entries.retain(|a| a.record.key != key);
            accounts.active = next_active;
        }
        account.auth.invalidate().await;
        if was_active {
            self.clear_models();
        }
        self.slot_delete_async(account.record.slot.clone()).await
    }

    pub async fn import_codex(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        let path = harness_process::user_home().ok_or(AuthError::InvalidConfig)?.join(".codex/auth.json");
        let metadata = tokio::fs::metadata(&path).await.map_err(|_| AuthError::LoginRequired)?;
        if metadata.len() > 1024 * 1024 {
            return Err(AuthError::InvalidTokens);
        }
        let text = tokio::fs::read_to_string(path).await.map_err(|_| AuthError::LoginRequired)?;
        let tokens = native::parse_codex_auth(&text)?;
        self.cancel();
        self.install_locked(tokens).await?;
        *self.login_state.lock().unwrap() = "complete".into();
        Ok(())
    }

    pub async fn logout(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.cancel();
        *self.login_state.lock().unwrap() = "idle".into();
        self.load().await?;
        let key = self.accounts.lock().unwrap().active.clone();
        if let Some(key) = key {
            self.delete_locked(&key).await?;
        }
        Ok(())
    }
}
