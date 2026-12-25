//! What an account has left, as the backend reports it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::time::{timeout, Duration};

use super::super::auth::AuthError;
use super::super::quota::QuotaSnapshot;
use super::super::{auth, native};
use super::accounts::{quota_now_ms, Account};
use super::ChatGptSession;

struct UsageRefreshGuard {
    in_flight: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl UsageRefreshGuard {
    fn enter(account: &Account) -> Self {
        account.usage_refresh_in_flight.store(true, Ordering::Release);
        Self {
            in_flight: Arc::clone(&account.usage_refresh_in_flight),
            notify: Arc::clone(&account.usage_refresh_notify),
        }
    }
}

impl Drop for UsageRefreshGuard {
    fn drop(&mut self) {
        self.in_flight.store(false, Ordering::Release);
        self.notify.notify_waiters();
    }
}

impl ChatGptSession {
    pub fn quota_snapshot(&self) -> QuotaSnapshot {
        if let Ok(account) = self.active() {
            return account.quota.lock().unwrap().clone();
        }
        #[cfg(feature = "test-support")]
        return self.test_quota.lock().unwrap().clone();
        #[cfg(not(feature = "test-support"))]
        QuotaSnapshot::default()
    }

    pub fn quota_snapshot_for_key(&self, key: &str) -> Option<QuotaSnapshot> {
        let accounts = self.accounts.lock().unwrap();
        if let Some(account) = accounts.entries.iter().find(|a| a.record.key == key) {
            return Some(account.quota.lock().unwrap().clone());
        }
        #[cfg(feature = "test-support")]
        if self
            .test_account
            .lock()
            .unwrap()
            .as_deref()
            .is_some_and(|id| blake3::hash(id.as_bytes()).to_hex().as_str() == key)
        {
            return Some(self.test_quota.lock().unwrap().clone());
        }
        None
    }

    #[cfg(feature = "test-support")]
    pub fn test_quota(&self) -> &std::sync::Mutex<QuotaSnapshot> {
        &self.test_quota
    }

    pub fn request_usage(&self) {
        for account in &self.accounts.lock().unwrap().entries {
            let now = auth::unix_now();
            let last = account.usage_attempt.load(Ordering::Acquire);
            if now.saturating_sub(last) >= 60
                && account.usage_attempt.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_ok()
            {
                let guard = UsageRefreshGuard::enter(account);
                let account = account.clone();
                tokio::spawn(async move {
                    let _guard = guard;
                    let _ = Self::refresh_usage(&account).await;
                });
            }
        }
    }

    /// Refresh one account's usage cache, sharing the per-account 60s throttle with
    /// request_usage: the caller that wins the CAS fetches, concurrent callers wait
    /// up to a bounded timeout for the in-flight refresh to finish (success or error).
    pub async fn refresh_usage_for_key(&self, key: &str) {
        const MAX_WAIT: Duration = Duration::from_secs(15);
        let account = self.accounts.lock().unwrap().entries.iter().find(|a| a.record.key == key).cloned();
        let Some(account) = account else { return };
        let before = account.quota.lock().unwrap().observed_at_ms;
        let now = auth::unix_now();
        let last = account.usage_attempt.load(Ordering::Acquire);
        if now.saturating_sub(last) >= 60
            && account.usage_attempt.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_ok()
        {
            let _guard = UsageRefreshGuard::enter(&account);
            let _ = Self::refresh_usage(&account).await;
            return;
        }
        let deadline = tokio::time::Instant::now() + MAX_WAIT;
        loop {
            let notified = account.usage_refresh_notify.notified();
            if !account.usage_refresh_in_flight.load(Ordering::Acquire)
                || account.quota.lock().unwrap().observed_at_ms != before
            {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return;
            }
            if timeout(remaining, notified).await.is_err() {
                return;
            }
        }
    }

    pub(super) async fn refresh_usage(account: &Account) -> Result<(), AuthError> {
        let sampled_at = quota_now_ms();
        let value = native::get_json(&account.auth, native::USAGE_URL).await?;
        account.quota.lock().unwrap().observe_usage(&value, sampled_at);
        Ok(())
    }
}
