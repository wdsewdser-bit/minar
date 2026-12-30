//! Another account, or credits, when the current one has reached its limit.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use harness_types::ProviderError;
use serde_json::Value;

use super::super::auth::AuthError;
use super::accounts::{quota_now_ms, Account, Accounts};
use super::ChatGptSession;
use crate::quota_reset::Cooldown;

impl ChatGptSession {
    /// A different selectable account, not the current account itself.
    pub fn can_rotate_to_another_account(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_quota_alternate.load(Ordering::Relaxed);
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts.auto_rotate && accounts.active().is_some_and(|active| accounts.alternate(active, now).is_some())
    }

    #[cfg(feature = "test-support")]
    pub fn set_test_quota_alternate(&self, available: bool) {
        self.test_quota_alternate.store(available, Ordering::Relaxed);
    }

    pub fn has_available_account(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return true;
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        if accounts.auto_rotate {
            accounts.entries.iter().any(|account| accounts.usable(account, now))
        } else {
            accounts.active().is_some_and(|account| accounts.usable(account, now))
        }
    }

    /// Server setting `credits_fallback`; off keeps behaviour identical to before.
    pub fn set_credits_fallback(&self, on: bool) {
        self.accounts.lock().unwrap().credits_fallback = on;
    }

    /// The active account is currently being used on credits (switch on, no subscription quota).
    pub fn active_on_credits(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_on_credits();
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts.active().is_some_and(|a| Self::on_credits(&accounts, a, now))
    }

    /// Work goes on without a break when the quota of the active account ends: the switch is on, and it has credits.
    pub fn active_can_go_on_with_credits(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_has_credits();
        }
        let accounts = self.accounts.lock().unwrap();
        accounts.credits_fallback && accounts.active().is_some_and(|a| a.credits_ok(quota_now_ms()))
    }

    /// On credits and a subscription account has quota again: a persistent run should wrap up and switch back.
    pub fn credits_switch_back_ready(&self) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.test_on_credits() && self.test_quota_alternate.load(Ordering::Relaxed);
        }
        let accounts = self.accounts.lock().unwrap();
        let now = quota_now_ms();
        accounts
            .active()
            .is_some_and(|a| Self::on_credits(&accounts, a, now) && accounts.alternate_subscription(a, now).is_some())
    }

    #[cfg(feature = "test-support")]
    fn test_has_credits(&self) -> bool {
        let quota = self.test_quota.lock().unwrap();
        self.accounts.lock().unwrap().credits_fallback && quota.credits.as_ref().is_some_and(|c| c.usable())
    }

    #[cfg(feature = "test-support")]
    fn test_on_credits(&self) -> bool {
        self.test_has_credits() && self.test_quota.lock().unwrap().windows.iter().any(|w| w.used_percent >= 100.0)
    }

    /// A quota rejection although credits were reported: stop trusting them until the estimated recovery.
    pub(super) fn deny_credits(&self, failed: &Account, message: &str, retry_after_ms: Option<u64>) {
        let now = quota_now_ms();
        if !self.accounts.lock().unwrap().credits_fallback || !failed.credits_ok(now) {
            return;
        }
        let until = crate::quota_reset_from_message(message, now)
            .or_else(|| {
                retry_after_ms
                    .and_then(|ms| i64::try_from(ms).ok())
                    .filter(|ms| *ms > 0)
                    .and_then(|ms| now.checked_add(ms))
            })
            .or_else(|| failed.quota_reset(now))
            .unwrap_or_else(|| now.saturating_add(crate::quota_backoff_ms(1)));
        failed.credits_denied_until.store(until, Ordering::Release);
    }

    /// True when the switch is on, this account has no subscription quota and runs on credits.
    pub(super) fn on_credits(accounts: &Accounts, account: &Account, now: i64) -> bool {
        accounts.credits_fallback && !account.eligible(now) && account.credits_ok(now)
    }

    /// Set an isolated account identity in offline cross-provider tests.
    #[cfg(feature = "test-support")]
    pub fn set_test_account(&self, id: &str) {
        *self.test_account.lock().unwrap() = Some(id.to_owned());
    }

    /// For an existing saved route, local readiness does not require a
    /// metadata round trip. The actual send still authenticates normally.
    pub async fn local_account_ready(&self) -> bool {
        let _op = self.operation.lock().await;
        self.load().await.is_ok()
            && (self.active().is_ok_and(|a| !a.needs_login.load(Ordering::Acquire))
                || self.can_rotate_to_another_account())
    }

    pub fn subscribe_rotations(&self) -> tokio::sync::watch::Receiver<()> {
        self.rotations.subscribe()
    }

    fn rotated(&self) {
        self.clear_models();
        self.rotations.send_replace(());
    }

    pub async fn set_auto_rotate(&self, enabled: bool) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let index = {
            let accounts = self.accounts.lock().unwrap();
            let mut index = accounts.index();
            index.auto_rotate = enabled;
            index
        };
        self.store_index_async(index).await?;
        self.accounts.lock().unwrap().auto_rotate = enabled;
        Ok(())
    }

    // Called only at the start of a turn that already needs a fresh cache.
    pub async fn rotate_at_cache_boundary(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let index = {
            let accounts = self.accounts.lock().unwrap();
            if !accounts.auto_rotate {
                return Ok(());
            }
            let now = quota_now_ms();
            let Some(active) = accounts.active() else {
                return Ok(());
            };
            // Running on credits: go back to a subscription account as soon as one has quota again.
            let back = if Self::on_credits(&accounts, active, now) {
                accounts.alternate_subscription(active, now)
            } else {
                None
            };
            let used = active.usage_pressure(now).filter(|used| *used >= 90.0);
            if used.is_none() && back.is_none() {
                return Ok(());
            }
            back.or_else(|| {
                accounts
                    .alternate(active, now)
                    .filter(|a| a.usage_pressure(now).is_some_and(|pressure| used.is_some_and(|used| pressure < used)))
            })
            .map(|next| {
                let mut index = accounts.index();
                index.active = Some(next.record.key.clone());
                index
            })
        };
        if let Some(index) = index {
            let next_active = index.active.clone();
            self.store_index_async(index).await?;
            self.accounts.lock().unwrap().active = next_active;
            self.rotated();
        }
        Ok(())
    }

    pub(super) async fn replacement_for(&self, bound: &Account) -> Result<Option<Account>, ProviderError> {
        let _op = self.operation.lock().await;
        let (next, index) = {
            let accounts = self.accounts.lock().unwrap();
            let now = quota_now_ms();
            if !accounts.auto_rotate {
                return Ok(None);
            }
            let Some(current) = accounts.entries.iter().find(|a| Arc::ptr_eq(&a.auth, &bound.auth)) else {
                return Err(AuthError::LoginRequired.into());
            };
            if current.eligible(now) {
                return Ok(None);
            }
            // Out of subscription quota: stay on credits unless a subscription account has recovered.
            if accounts.credits_fallback
                && current.credits_ok(now)
                && accounts.alternate_subscription(current, now).is_none()
            {
                return Ok(None);
            }
            let next = accounts.alternate(current, now).cloned().ok_or_else(|| accounts.all_cooling(now))?;
            if current.needs_login.load(Ordering::Acquire) {
                eprintln!("[chatgpt] The current account must log in again; another account is used");
            }
            let index = (accounts.active.as_ref() == Some(&bound.record.key)).then(|| {
                let mut index = accounts.index();
                index.active = Some(next.record.key.clone());
                index
            });
            (next, index)
        };
        if let Some(index) = index {
            let next_active = index.active.clone();
            self.store_index_async(index).await?;
            self.accounts.lock().unwrap().active = next_active;
            self.rotated();
        }
        Ok(Some(next))
    }

    pub(super) async fn on_exhausted(
        &self,
        failed: &Account,
        error: &ProviderError,
        retry: bool,
    ) -> Result<Option<Account>, ProviderError> {
        let ProviderError::RateLimited { message, retry_after_ms } = error else {
            return Ok(None);
        };
        if !message
            .split_once('{')
            .and_then(|(_, json)| serde_json::from_str::<Value>(&format!("{{{json}")).ok())
            .is_some_and(|value| value["quota_exhausted"] == true)
        {
            return Ok(None);
        }
        self.deny_credits(failed, message, *retry_after_ms);
        let _op = self.operation.lock().await;
        let (position, now, cooldown, index, next) = {
            let accounts = self.accounts.lock().unwrap();
            if !accounts.auto_rotate {
                return Ok(None);
            }
            let Some(position) = accounts.entries.iter().position(|a| Arc::ptr_eq(&a.auth, &failed.auth)) else {
                return Ok(None);
            };
            let now = quota_now_ms();
            let reset = crate::quota_reset_from_message(message, now)
                .or_else(|| {
                    retry_after_ms
                        .and_then(|ms| i64::try_from(ms).ok())
                        .filter(|ms| *ms > 0)
                        .and_then(|ms| now.checked_add(ms))
                })
                .or_else(|| failed.quota_reset(now));
            let cooldown = Cooldown::from_reset(now, reset, accounts.entries[position].record.cooldown);
            let mut index = accounts.index();
            index.accounts[position].cooldown = Some(cooldown);
            let next = accounts.alternate(failed, now).cloned();
            if accounts.active.as_deref() == Some(failed.record.key.as_str()) {
                if let Some(a) = &next {
                    index.active = Some(a.record.key.clone());
                }
            }
            (position, now, cooldown, index, next)
        };
        let next_active = index.active.clone();
        self.store_index_async(index).await?;
        let (rotated, all_cooling) = {
            let mut accounts = self.accounts.lock().unwrap();
            accounts.entries[position].record.cooldown = Some(cooldown);
            let rotated = if accounts.active != next_active {
                accounts.active = next_active;
                true
            } else {
                false
            };
            let all_cooling = next.is_none().then(|| accounts.all_cooling(now));
            (rotated, all_cooling)
        };
        if rotated {
            self.rotated();
        }
        if let Some(err) = all_cooling {
            return Err(err);
        }
        Ok(next.filter(|_| retry))
    }
}
