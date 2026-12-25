//! Quota of the default login and of each account.

use std::path::Path;
use std::sync::Arc;

use harness_types::ProviderError;

use super::AgyBridge;
use crate::{AgyQuotaSnapshot, BoxFuture};

impl AgyBridge {
    /// Runs `agy usage --json` and reads both quota buckets.
    pub fn query_usage(&self) -> BoxFuture<Result<AgyQuotaSnapshot, ProviderError>> {
        self.query_usage_for(None)
    }

    /// Same for the account logged in under `account_dir`; `None` is the default login.
    pub fn query_usage_for(&self, account_dir: Option<&Path>) -> BoxFuture<Result<AgyQuotaSnapshot, ProviderError>> {
        self.usage_probe_for(account_dir).query()
    }

    fn usage_probe_for(&self, account_dir: Option<&Path>) -> Arc<crate::agy_usage::UsageProbe> {
        let Some(dir) = account_dir else {
            return Arc::clone(&self.usage_probe);
        };
        let mut probes = self.account_usage.lock().expect("account_usage");
        Arc::clone(probes.entry(dir.to_owned()).or_insert_with(|| self.usage_probe.for_account(dir)))
    }

    /// Read cache and trigger one background refresh without awaiting CLI.
    pub fn cached_usage(&self) -> crate::agy_usage::UsageSnapshot {
        self.cached_usage_for(None)
    }

    pub fn cached_usage_for(&self, account_dir: Option<&Path>) -> crate::agy_usage::UsageSnapshot {
        self.usage_probe_for(account_dir).snapshot()
    }

    /// Manual refresh: probe again without waiting for the cache to expire; returns at once as well.
    pub fn refresh_usage_for(&self, account_dir: Option<&Path>) -> crate::agy_usage::UsageSnapshot {
        self.usage_probe_for(account_dir).refresh()
    }
}
