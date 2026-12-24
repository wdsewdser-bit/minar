//! The stored accounts: which one serves the next request, and when one that failed comes back.

use harness_types::ProviderError;
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyCooldown {
    pub until: i64,
    pub estimated: bool,
    pub attempts: u8,
}

impl AgyCooldown {
    pub fn from_reset(now: i64, reset: Option<i64>, previous: Option<&Self>) -> Self {
        // Requests that were already running when the account hit its limit report it once more.
        // That is still the same round: keep the cooldown, or the reset time, that it started with.
        if let (None, Some(current)) = (reset, previous.filter(|c| c.until > now)) {
            return current.clone();
        }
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyAccountRecord {
    pub key: String,
    pub slot: String,
    pub email: Option<String>,
    #[serde(default)]
    pub added_at_ms: Option<i64>,
    #[serde(default)]
    pub last_used_at_ms: Option<i64>,
    #[serde(default)]
    pub needs_login: bool,
    #[serde(default)]
    pub cooldown: Option<AgyCooldown>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl AgyAccountRecord {
    pub(super) fn selected(&self) -> SelectedAgyAccount {
        SelectedAgyAccount { key: self.key.clone(), slot: self.slot.clone(), email: self.email.clone() }
    }

    pub fn active_cooldown(&self, now: i64) -> Option<&AgyCooldown> {
        self.cooldown.as_ref().filter(|c| c.until > now)
    }

    pub fn eligible(&self, now: i64) -> bool {
        !self.needs_login && self.active_cooldown(now).is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgyAccountIndex {
    #[serde(default)]
    pub accounts: Vec<AgyAccountRecord>,
    #[serde(default)]
    pub active: Option<String>,
    #[serde(default = "default_true")]
    pub auto_rotate: bool,
}

impl Default for AgyAccountIndex {
    fn default() -> Self {
        Self { accounts: Vec::new(), active: None, auto_rotate: true }
    }
}

impl AgyAccountIndex {
    /// Position of the account the next request would use. If none can serve it, the active one.
    pub(super) fn current(&self, now: i64) -> Option<usize> {
        if self.accounts.is_empty() {
            return None;
        }
        let active = self.active.as_deref().and_then(|k| self.accounts.iter().position(|a| a.key == k)).unwrap_or(0);
        if self.accounts[active].eligible(now) || !self.auto_rotate {
            return Some(active);
        }
        Some(find_next_eligible_index(&self.accounts, active, now).unwrap_or(active))
    }

    /// Makes the next account that can serve requests the active one.
    pub(super) fn rotate_from(&mut self, failed: usize, now: i64) -> Option<SelectedAgyAccount> {
        if !self.auto_rotate {
            return None;
        }
        let next = find_next_eligible_index(&self.accounts, failed, now)?;
        let selected = self.accounts[next].selected();
        self.active = Some(selected.key.clone());
        Some(selected)
    }

    /// Why no request can run: `account` is out of service, or every one is when they rotate.
    pub(super) fn unavailable(&self, account: usize, now: i64) -> ProviderError {
        if self.auto_rotate {
            all_accounts_unavailable_error(&self.accounts, now)
        } else {
            single_account_unavailable_error(&self.accounts[account], now)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedAgyAccount {
    pub key: String,
    pub slot: String,
    pub email: Option<String>,
}

pub fn account_key_for_email(email: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"agy-account:");
    hasher.update(email.trim().to_ascii_lowercase().as_bytes());
    hasher.finalize().to_hex()[..32].to_owned()
}

pub(super) fn find_next_eligible_index(accounts: &[AgyAccountRecord], start_idx: usize, now: i64) -> Option<usize> {
    let len = accounts.len();
    if len <= 1 {
        return None;
    }
    for step in 1..len {
        let idx = (start_idx + step) % len;
        if accounts[idx].eligible(now) {
            return Some(idx);
        }
    }
    None
}

/// Whether a rejected request may work again without the user doing anything: a 403 can be about one
/// model or a passing policy decision. A dead login (401) and the reasons listed here are not.
pub(super) fn is_temporary_denial(message: &str) -> bool {
    let denied = ["HTTP 403", "code 403", "PERMISSION_DENIED"];
    let lasting = [
        "UNAUTHENTICATED",
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
        "ACCOUNT_STATE_INVALID",
        "USER_BLOCKED_BY_ADMIN",
        "CONSUMER_SUSPENDED",
    ];
    denied.iter().any(|s| message.contains(s)) && !lasting.iter().any(|s| message.contains(s))
}

fn single_account_unavailable_error(acc: &AgyAccountRecord, now: i64) -> ProviderError {
    let who = acc.email.as_deref().unwrap_or(acc.slot.as_str());
    if acc.needs_login {
        return ProviderError::AuthRequired { message: format!("AGY account {who} requires re-login") };
    }
    if let Some(cd) = acc.active_cooldown(now) {
        let at = chrono::DateTime::from_timestamp_millis(cd.until)
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| cd.until.to_string());
        return ProviderError::RateLimited {
            message: format!(
                "AGY account {who} is cooling down until {at}{}",
                if cd.estimated { " (local estimate)" } else { "" }
            ),
            retry_after_ms: Some((cd.until - now).max(0) as u64),
        };
    }
    ProviderError::AuthRequired { message: format!("AGY account {who} is unavailable") }
}

pub(super) fn all_accounts_unavailable_error(accounts: &[AgyAccountRecord], now: i64) -> ProviderError {
    let earliest =
        accounts.iter().filter(|a| !a.needs_login).filter_map(|a| a.active_cooldown(now)).min_by_key(|c| c.until);
    if let Some(recovery) = earliest {
        let at = chrono::DateTime::from_timestamp_millis(recovery.until)
            .map(|t| t.to_rfc3339())
            .unwrap_or_else(|| recovery.until.to_string());
        ProviderError::RateLimited {
            message: format!(
                "All AGY accounts are cooling down; earliest recovery {at}{}",
                if recovery.estimated { " (local estimate)" } else { "" }
            ),
            retry_after_ms: Some((recovery.until - now).max(0) as u64),
        }
    } else {
        ProviderError::AuthRequired { message: "All AGY accounts require re-login".to_owned() }
    }
}
