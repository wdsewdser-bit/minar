//! A catalog-only reservation for a *new* root run. No prompt, run budget,
//! encrypted state, prepared wire or bearer is copied between accounts.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::time::timeout;

use super::accounts::quota_now_ms;
use super::{Account, ChatGptSession};
use crate::chatgpt::persistent::{self};
use crate::chatgpt::{auth, AuthError};

/// Local, non-secret state needed if the old release has to reattach.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct HotPersistentState {
    account: String,
    started_at_ms: i64,
    policy: persistent::Policy,
}

pub struct PersistentHandoff {
    source: String,
    target: Account,
    epoch: u64,
    catalog: Vec<Value>,
    threshold: u8,
    /// Chosen only because no subscription account has quota: the target runs on credits.
    credits: bool,
}

impl PersistentHandoff {
    pub fn target_key(&self) -> &str {
        &self.target.record.key
    }
}

fn below_threshold(account: &Account, now: i64, threshold: u8) -> bool {
    account.eligible(now) && account.usage_pressure(now).is_some_and(|used| used < f64::from(threshold))
}

impl ChatGptSession {
    pub fn export_hot_persistent(&self, run: &str) -> Option<HotPersistentState> {
        let (account, started_at) = self.persistent_runs.lock().unwrap().get(run)?.clone();
        if self.current_account_key().as_deref() != Some(account.as_str()) {
            return None;
        }
        let policy =
            self.persistent_policy.lock().unwrap().as_ref().filter(|(key, _)| key == &account).map(|(_, p)| p.clone());
        #[cfg(feature = "test-support")]
        let policy = policy.or_else(|| {
            self.test_account
                .lock()
                .unwrap()
                .as_ref()
                .map(|_| persistent::Policy { budget_seconds: 86_400, refresh_seconds: None })
        });
        Some(HotPersistentState { account, started_at_ms: started_at.timestamp_millis(), policy: policy? })
    }

    pub async fn restore_hot_persistent(&self, run: &str, state: HotPersistentState) -> bool {
        let _op = self.operation.lock().await;
        if self.current_account_key().is_none() && self.load().await.is_err() {
            return false;
        }
        if self.current_account_key().as_deref() != Some(state.account.as_str())
            || self.active().is_ok_and(|a| a.unreadable)
            || !(1..=86_400).contains(&state.policy.budget_seconds)
            || state.policy.refresh_seconds.is_some_and(|v| !(1..state.policy.budget_seconds).contains(&v))
        {
            return false;
        }
        let Some(started_at) = chrono::DateTime::from_timestamp_millis(state.started_at_ms) else {
            return false;
        };
        *self.persistent_policy.lock().unwrap() = Some((state.account.clone(), state.policy));
        self.persistent_runs.lock().unwrap().insert(run.to_owned(), (state.account, started_at));
        true
    }

    pub fn persistent_account_key(&self, run: &str) -> Option<String> {
        self.persistent_runs.lock().unwrap().get(run).map(|(key, _)| key.clone())
    }

    #[cfg(feature = "test-support")]
    pub fn pin_test_persistent_run(&self, run: &str) {
        let key = self.current_account_key().expect("set test account first");
        self.persistent_runs.lock().unwrap().insert(run.to_owned(), (key, chrono::Utc::now()));
    }

    pub fn persistent_target_ready(&self, key: &str) -> bool {
        #[cfg(feature = "test-support")]
        if self.test_account.lock().unwrap().is_some() {
            return self.current_account_key().as_deref() == Some(key)
                && self.test_quota_alternate.load(Ordering::Acquire);
        }
        let accounts = self.accounts.lock().unwrap();
        accounts.auto_rotate
            && accounts.active().is_some_and(|account| {
                account.record.key == key
                    && accounts.usable(account, quota_now_ms())
                    && self.persistent_policy_for(account).is_some()
            })
    }

    /// Consult alternate accounts' own catalogs without activating an account.
    /// A missing reading is not proof that a new long-running turn can start.
    pub async fn reserve_persistent_handoff(
        &self,
        source: &str,
        threshold: u8,
        blocked: &std::collections::BTreeSet<String>,
    ) -> Option<PersistentHandoff> {
        // The normal usage poll is fire-and-forget. A stale backup reading
        // cannot prove eligibility, so await metadata priming before choosing.
        let unknown: Vec<_> = {
            let accounts = self.accounts.lock().unwrap();
            if !accounts.auto_rotate || accounts.active.as_deref() != Some(source) {
                return None;
            }
            let now = quota_now_ms();
            accounts
                .entries
                .iter()
                .filter(|a| {
                    a.record.key != source
                        && !blocked.contains(&a.record.key)
                        && a.eligible(now)
                        && a.usage_pressure(now).is_none()
                })
                .cloned()
                .collect()
        };
        let mut refresh = tokio::task::JoinSet::new();
        for account in unknown {
            refresh.spawn(async move {
                let now = auth::unix_now();
                let last = account.usage_attempt.load(Ordering::Acquire);
                if now.saturating_sub(last) >= 60
                    && account.usage_attempt.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire).is_ok()
                {
                    let _ = Self::refresh_usage(&account).await;
                } else if now.saturating_sub(account.usage_attempt.load(Ordering::Acquire)) <= 3 {
                    // A regular pool refresh may already hold this slot.
                    let _ = timeout(Duration::from_secs(3), async {
                        while account.usage_pressure(quota_now_ms()).is_none() {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    })
                    .await;
                }
            });
        }
        let _ = timeout(Duration::from_secs(3), async { while refresh.join_next().await.is_some() {} }).await;
        // Do not cancel a real sample just because this notice could not wait.
        refresh.detach_all();
        self.reserve_with(source, threshold, blocked, Self::fetch_models).await
    }

    pub(super) async fn reserve_with<F, Fut>(
        &self,
        source: &str,
        threshold: u8,
        blocked: &std::collections::BTreeSet<String>,
        mut fetch: F,
    ) -> Option<PersistentHandoff>
    where
        F: FnMut(Account) -> Fut,
        Fut: std::future::Future<Output = Result<Value, AuthError>>,
    {
        let (mut candidates, epoch, credits) = {
            let accounts = self.accounts.lock().unwrap();
            if !accounts.auto_rotate || accounts.active.as_deref() != Some(source) {
                return None;
            }
            let now = quota_now_ms();
            let mut candidates: Vec<_> = accounts
                .entries
                .iter()
                .filter(|a| {
                    a.record.key != source && !blocked.contains(&a.record.key) && below_threshold(a, now, threshold)
                })
                .map(|a| (a.usage_pressure(now).unwrap_or(100.0), a.clone()))
                .collect::<Vec<_>>();
            // Credits only when the source itself cannot continue and no subscription account can take over.
            let mut credits = false;
            if candidates.is_empty()
                && accounts.credits_fallback
                && accounts.entries.iter().find(|a| a.record.key == source).is_some_and(|s| !accounts.usable(s, now))
            {
                candidates = accounts
                    .entries
                    .iter()
                    .filter(|a| a.record.key != source && !blocked.contains(&a.record.key) && a.credits_ok(now))
                    .map(|a| (100.0, a.clone()))
                    .collect();
                credits = !candidates.is_empty();
            }
            (candidates, self.discovery_epoch.load(Ordering::Acquire), credits)
        };
        candidates.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Bound the whole catalog pass as well as each account. No inference probes.
        let end = tokio::time::Instant::now() + Duration::from_secs(12);
        for (_, account) in candidates {
            let deadline = end.min(tokio::time::Instant::now() + Duration::from_secs(4));
            if tokio::time::Instant::now() >= end {
                break;
            }
            let Ok(Ok(result)) = tokio::time::timeout_at(deadline, fetch(account.clone())).await else {
                continue;
            };
            let Some(catalog) = result["models"].as_array() else {
                continue;
            };
            if catalog.iter().any(|m| persistent::Policy::from_model(m).is_some()) {
                return Some(PersistentHandoff {
                    source: source.into(),
                    target: account,
                    epoch,
                    catalog: catalog.clone(),
                    threshold,
                    credits,
                });
            }
        }
        None
    }

    /// Called at an idle boundary, after rechecking the durable wait and session.
    /// No await or network here. Reject even a switch away and back during discovery.
    pub fn activate_persistent_handoff(&self, reservation: PersistentHandoff) -> Result<bool, AuthError> {
        let Ok(_op) = self.operation.try_lock() else {
            return Ok(false);
        };
        let mut accounts = self.accounts.lock().unwrap();
        if !accounts.auto_rotate
            || accounts.active.as_deref() != Some(&reservation.source)
            || self.discovery_epoch.load(Ordering::Acquire) != reservation.epoch
        {
            return Ok(false);
        }
        let Some(target) =
            accounts.entries.iter().find(|a| Arc::ptr_eq(&a.auth, &reservation.target.auth)).filter(|t| {
                below_threshold(t, quota_now_ms(), reservation.threshold)
                    || (reservation.credits && accounts.credits_fallback && t.credits_ok(quota_now_ms()))
            })
        else {
            return Ok(false);
        };
        let mut index = accounts.index();
        index.active = Some(target.record.key.clone());
        self.storage.store_index(&index)?;
        self.discovery_epoch.fetch_add(1, Ordering::AcqRel);
        self.apply_catalog(target, &reservation.catalog)?;
        accounts.active = index.active;
        self.rotations.send_replace(());
        Ok(true)
    }
}
