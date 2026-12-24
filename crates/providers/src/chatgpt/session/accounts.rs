//! One signed-in account, the list of them, and the choice of the one that answers next.

use crate::chatgpt::keyring::FastMode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use harness_types::ProviderError;

use super::super::auth::{AuthError, AuthManager};
use super::super::keyring::{AccountIndex, AccountRecord, Cooldown};
use super::super::quota::QuotaSnapshot;

pub(super) fn quota_now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

#[derive(Clone)]
pub(super) struct Account {
    pub(super) record: AccountRecord,
    pub(super) account_id: String,
    pub(super) user_id: Option<String>,
    pub(super) auth: Arc<AuthManager>,
    pub(super) quota: Arc<Mutex<QuotaSnapshot>>,
    pub(super) usage_attempt: Arc<AtomicU64>,
    pub(super) usage_refresh_in_flight: Arc<AtomicBool>,
    pub(super) usage_refresh_notify: Arc<tokio::sync::Notify>,
    pub(super) needs_login: Arc<AtomicBool>,
    /// The stored login cannot be read: listed and kept, but unused until it can be.
    pub(super) unreadable: bool,
    /// The backend refused a request although credits were reported: ignore credits until then.
    pub(super) credits_denied_until: Arc<std::sync::atomic::AtomicI64>,
}

impl Account {
    pub(super) fn is_team(&self) -> bool {
        matches!(self.record.plan_type.as_deref(), Some("team" | "business" | "chatgpt_team" | "chatgpt_business"))
    }

    pub(super) fn cooldown(&self, now: i64) -> Option<Cooldown> {
        self.record.cooldown.filter(|c| c.until > now) // expired estimates only inform backoff
    }
    pub(super) fn usage_pressure(&self, now: i64) -> Option<f64> {
        let quota = self.quota.lock().unwrap();
        quota
            .windows
            .iter()
            .filter(|w| w.limit_id == "codex" && matches!(w.window_minutes, 300 | 10080))
            .filter(|w| (0..=300_000).contains(&now.saturating_sub(w.observed_at_ms)))
            .filter(|w| w.reset_at_ms.is_none_or(|at| at > now))
            .map(|w| w.used_percent)
            .max_by(f64::total_cmp)
    }
    pub(super) fn eligible(&self, now: i64) -> bool {
        !self.needs_login.load(Ordering::Acquire)
            && self.cooldown(now).is_none()
            && self.usage_pressure(now).is_none_or(|used| used < 100.0)
    }

    /// Credits explicitly reported usable recently; unknown or stale never counts.
    pub(super) fn credits_ok(&self, now: i64) -> bool {
        !self.needs_login.load(Ordering::Acquire)
            && now >= self.credits_denied_until.load(Ordering::Acquire)
            && self
                .quota
                .lock()
                .unwrap()
                .credits
                .as_ref()
                .is_some_and(|c| c.usable() && (0..=3_600_000).contains(&now.saturating_sub(c.observed_at_ms)))
    }

    pub(super) fn quota_reset(&self, now: i64) -> Option<i64> {
        let quota = self.quota.lock().unwrap();
        let windows = || {
            quota
                .windows
                .iter()
                .filter(|w| w.limit_id == "codex" && matches!(w.window_minutes, 300 | 10080))
                .filter(|w| (0..=300_000).contains(&now.saturating_sub(w.observed_at_ms)))
                .filter_map(|w| Some((w.used_percent, w.reset_at_ms.filter(|at| *at > now)?)))
        };
        windows()
            .filter(|(used, _)| *used >= 100.0)
            .map(|(_, at)| at)
            .max()
            .or_else(|| windows().max_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, at)| at))
    }
}

impl Cooldown {
    pub(super) fn from_reset(now: i64, reset: Option<i64>, previous: Option<Self>) -> Self {
        let attempts = if reset.is_some() {
            0
        } else {
            previous.filter(|c| c.estimated).map_or(1, |c| c.attempts.saturating_add(1))
        };
        Self {
            until: reset.unwrap_or_else(|| now.saturating_add(crate::quota_backoff_ms(attempts))),
            estimated: reset.is_none(),
            attempts,
        }
    }
}

pub(super) struct Accounts {
    pub(super) entries: Vec<Account>,
    pub(super) active: Option<String>,
    pub(super) auto_rotate: bool,
    pub(super) fast_mode: FastMode,
    /// Runtime-only switch (server settings): use credit-bearing accounts when no subscription quota is left.
    pub(super) credits_fallback: bool,
}

impl Default for Accounts {
    fn default() -> Self {
        Self {
            entries: vec![],
            active: None,
            auto_rotate: true,
            fast_mode: FastMode::default(),
            credits_fallback: false,
        }
    }
}

impl Accounts {
    pub(super) fn active(&self) -> Option<&Account> {
        self.entries.iter().find(|a| Some(&a.record.key) == self.active.as_ref())
    }
    /// Choose only from configured accounts. Prefer a fresh low reading over an
    /// unknown one; ties retain the user's configured order.
    pub(super) fn alternate(&self, failed: &Account, now: i64) -> Option<&Account> {
        self.alternate_subscription(failed, now).or_else(|| self.alternate_credits(failed, now))
    }
    /// Only reachable when the switch is on: an account with explicit credits, in configured order.
    fn alternate_credits(&self, failed: &Account, now: i64) -> Option<&Account> {
        if !self.credits_fallback {
            return None;
        }
        self.entries.iter().find(|a| a.record.key != failed.record.key && a.credits_ok(now))
    }
    /// Subscription quota or credits keep this account usable (credits only with the switch on).
    pub(super) fn usable(&self, account: &Account, now: i64) -> bool {
        account.eligible(now) || (self.credits_fallback && account.credits_ok(now))
    }
    pub(super) fn alternate_subscription(&self, failed: &Account, now: i64) -> Option<&Account> {
        self.entries
            .iter()
            .filter(|candidate| candidate.record.key != failed.record.key && candidate.eligible(now))
            .map(|candidate| (candidate, candidate.usage_pressure(now).unwrap_or(f64::INFINITY)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(candidate, _)| candidate)
    }

    pub(super) fn all_cooling(&self, now: i64) -> ProviderError {
        let Some(recovery) = self
            .entries
            .iter()
            .filter(|a| !a.needs_login.load(Ordering::Acquire))
            .filter_map(|a| {
                a.cooldown(now).or_else(|| {
                    a.usage_pressure(now).filter(|used| *used >= 100.0)?;
                    let reset = a.quota_reset(now);
                    Some(Cooldown::from_reset(now, reset, a.record.cooldown))
                })
            })
            .min_by_key(|c| c.until)
        else {
            return AuthError::LoginRequired.into();
        };
        let at = chrono::DateTime::from_timestamp_millis(recovery.until)
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| recovery.until.to_string());
        ProviderError::RateLimited {
            message: format!(
                "All ChatGPT accounts are cooling down; earliest recovery {at}{}",
                if recovery.estimated { " (local estimate)" } else { "" }
            ),
            retry_after_ms: Some((recovery.until - now) as u64),
        }
    }
    pub(super) fn index(&self) -> AccountIndex {
        AccountIndex {
            accounts: self.entries.iter().map(|a| a.record.clone()).collect(),
            active: self.active.clone(),
            auto_rotate: self.auto_rotate,
            fast_mode: self.fast_mode,
        }
    }
}
