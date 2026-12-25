//! Learns which models lose their prompt cache when only the thinking level changes.
//!
//! The first request after such an in-place switch tells: a cache read below half of the previous one means
//! the provider dropped the prefix although its capabilities promise otherwise. From then on the model counts
//! as not switchable in place. The list is one `meta` row, so every session of the store knows it, and an
//! entry ends after seven days, because providers change.

use std::collections::{BTreeMap, BTreeSet};

use harness_store::{meta, Store, StoreError};
use harness_types::{EphemeralNotification, PersistentEvent, ProviderId};
use serde::{Deserialize, Serialize};

/// Warning code of a new downgrade.
pub const CACHE_INVALIDATION_WARNING_CODE: &str = "CACHE_INVALIDATION_GUARD_DOWNGRADED";

/// Warning code of a downgrade that only this process knows, because it could not be stored.
pub const CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE: &str = "CAPABILITY_DOWNGRADE_STORE_PERSIST_FAILED";

/// The capability that gets downgraded, as named in events and records.
pub const CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH: &str = "lossless_thinking_switch";

/// Version of the declared capabilities. A new version ends the downgrades learnt under the old one.
pub const CAPABILITY_TABLE_VERSION: &str = "v1";

/// How long a downgrade applies.
pub const CAPABILITY_DOWNGRADE_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// A cache read that falls by more than this share of the previous one is a lost cache.
pub const CACHE_DROP_THRESHOLD_PERCENT: u64 = 50;

/// The `meta` row that holds the downgrades of all sessions.
const DOWNGRADES_KEY: &str = "capability_downgrades";

/// A model on one provider: the same model may keep its cache on one channel and lose it on another.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ModelChannelKey {
    pub provider_id: ProviderId,
    pub model_id: String,
}

impl ModelChannelKey {
    pub fn new(provider_id: ProviderId, model_id: impl Into<String>) -> Self {
        Self { provider_id, model_id: model_id.into() }
    }
}

/// One stored downgrade.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DowngradeRecord {
    pub provider_id: ProviderId,
    pub model_id: String,
    pub capability_table_version: String,
    pub capability: String,
    pub downgraded_at_ms: i64,
    pub expected_cache_read: u64,
    pub actual_cache_read: u64,
}

impl DowngradeRecord {
    fn applies(&self, table_version: &str, now_ms: i64) -> bool {
        self.capability_table_version == table_version
            && now_ms.saturating_sub(self.downgraded_at_ms) <= CAPABILITY_DOWNGRADE_TTL_MS
    }
}

/// The downgrades that still apply.
pub fn load_downgrades(store: &Store, table_version: &str, now_ms: i64) -> Result<Vec<DowngradeRecord>, StoreError> {
    let mut records = decode_downgrades(store.read_with(|conn| meta::get_raw(conn, DOWNGRADES_KEY))?);
    records.retain(|record| record.applies(table_version, now_ms));
    Ok(records)
}

/// Stores a downgrade in place of an older one of the same model and drops those that no longer apply.
pub fn save_downgrade(store: &Store, record: DowngradeRecord) -> Result<(), StoreError> {
    store.write_with(move |tx, _| {
        let mut records = decode_downgrades(meta::get_raw(tx, DOWNGRADES_KEY)?);
        records.retain(|old| {
            old.applies(&record.capability_table_version, record.downgraded_at_ms)
                && (&old.provider_id, &old.model_id) != (&record.provider_id, &record.model_id)
        });
        records.push(record);
        meta::set(tx, DOWNGRADES_KEY, &records)
    })
}

/// A damaged list counts as empty and the next save replaces it: a session must not fail to start over
/// something that is learnt again with one more cache miss.
fn decode_downgrades(raw: Option<String>) -> Vec<DowngradeRecord> {
    let Some(raw) = raw else { return Vec::new() };
    serde_json::from_str(&raw).unwrap_or_else(|err| {
        eprintln!("meta row {DOWNGRADES_KEY} is unreadable ({err}); starting without downgrades");
        Vec::new()
    })
}

/// A thinking switch in place whose first cache read is still to come.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSwitchCheck {
    pub key: ModelChannelKey,
    pub expected_cache_read: u64,
    /// `Once` and `Turn` overrides end with their turn and take the check along; `Pinned` ones do not.
    pub is_temporary: bool,
}

/// A new downgrade: the event for the session log and the warning for the user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CacheDowngradeEvent {
    pub key: ModelChannelKey,
    pub capability_table_version: String,
    pub expected_cache_read: u64,
    pub actual_cache_read: u64,
    pub drop_percent: u64,
    pub persistent_event: PersistentEvent,
    pub notification: EphemeralNotification,
}

impl CacheDowngradeEvent {
    pub fn record(&self, downgraded_at_ms: i64) -> DowngradeRecord {
        DowngradeRecord {
            provider_id: self.key.provider_id.clone(),
            model_id: self.key.model_id.clone(),
            capability_table_version: self.capability_table_version.clone(),
            capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.to_owned(),
            downgraded_at_ms,
            expected_cache_read: self.expected_cache_read,
            actual_cache_read: self.actual_cache_read,
        }
    }

    pub(crate) fn not_saved_warning(&self, err: &StoreError) -> EphemeralNotification {
        EphemeralNotification::ServerWarning {
            code: CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE.to_owned(),
            message: format!(
                "The lower capability of {}/{} could not be saved ({err}); it still applies while this process runs",
                self.key.provider_id.0, self.key.model_id
            ),
        }
    }
}

/// Watches the cache reads of one session.
#[derive(Clone, Debug, Default)]
pub struct CacheInvalidationGuard {
    downgraded: BTreeSet<ModelChannelKey>,
    last_cache_read: BTreeMap<ModelChannelKey, u64>,
    pending_check: Option<PendingSwitchCheck>,
}

impl CacheInvalidationGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// A guard that starts with what earlier sessions learnt.
    pub fn with_downgrades(records: impl IntoIterator<Item = DowngradeRecord>) -> Self {
        let downgraded = records.into_iter().map(|rec| ModelChannelKey::new(rec.provider_id, rec.model_id)).collect();
        Self { downgraded, ..Self::default() }
    }

    /// What the provider declares, unless the model was seen losing its cache.
    pub fn effective_lossless_thinking_switch(&self, provider_id: &ProviderId, model_id: &str, declared: bool) -> bool {
        declared && !self.is_downgraded(provider_id, model_id)
    }

    pub fn is_downgraded(&self, provider_id: &ProviderId, model_id: &str) -> bool {
        self.downgraded.contains(&ModelChannelKey::new(provider_id.clone(), model_id))
    }

    pub fn pending_check(&self) -> Option<&PendingSwitchCheck> {
        self.pending_check.as_ref()
    }

    pub fn clear_pending(&mut self) {
        self.pending_check = None;
    }

    /// Drops the check of an override that ended with its turn.
    pub fn clear_temporary_pending(&mut self) {
        if self.pending_check.as_ref().is_some_and(|p| p.is_temporary) {
            self.pending_check = None;
        }
    }

    /// The window was replaced, so no earlier cache read says anything about the next one.
    pub fn on_all_context_compacted(&mut self) {
        self.last_cache_read.clear();
        self.pending_check = None;
    }

    /// Call this when only the thinking level changes: the next cache read of the model gets checked.
    pub fn arm_in_place_thinking_switch(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        declared_lossless: bool,
        is_temporary: bool,
    ) {
        self.pending_check = None;
        if !self.effective_lossless_thinking_switch(provider_id, model_id, declared_lossless) {
            return;
        }
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        // Without an earlier read there is nothing to compare with.
        let expected_cache_read = self.last_cache_read.get(&key).copied().unwrap_or(0);
        if expected_cache_read > 0 {
            self.pending_check = Some(PendingSwitchCheck { key, expected_cache_read, is_temporary });
        }
    }

    /// Takes the cache read of a finished request. Returns the downgrade if the pending switch lost the cache.
    pub fn observe_usage(
        &mut self,
        provider_id: &ProviderId,
        model_id: &str,
        cache_read_tokens: u64,
    ) -> Option<CacheDowngradeEvent> {
        let key = ModelChannelKey::new(provider_id.clone(), model_id);
        self.last_cache_read.insert(key.clone(), cache_read_tokens);

        let expected = self.pending_check.take().filter(|pending| pending.key == key)?.expected_cache_read;
        let dropped = u128::from(expected.saturating_sub(cache_read_tokens)) * 100;
        if dropped <= u128::from(expected) * u128::from(CACHE_DROP_THRESHOLD_PERCENT) {
            return None;
        }
        let drop_percent = (dropped / u128::from(expected)) as u64;
        self.downgraded.insert(key.clone());

        let persistent_event = PersistentEvent::BackendCapabilityDowngraded {
            provider_id: key.provider_id.clone(),
            model_id: key.model_id.clone(),
            capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.to_owned(),
            expected_cache_read: expected,
            actual_cache_read: cache_read_tokens,
            capability_table_version: CAPABILITY_TABLE_VERSION.to_owned(),
        };
        let notification = EphemeralNotification::ServerWarning {
            code: CACHE_INVALIDATION_WARNING_CODE.to_owned(),
            message: format!(
                "After a change of the thinking level with the same model on {}/{}, cache_read fell from {expected} to {cache_read_tokens} (by {drop_percent}% > {CACHE_DROP_THRESHOLD_PERCENT}%); lossless_thinking_switch is now false for it",
                key.provider_id.0, key.model_id
            ),
        };
        Some(CacheDowngradeEvent {
            key,
            capability_table_version: CAPABILITY_TABLE_VERSION.to_owned(),
            expected_cache_read: expected,
            actual_cache_read: cache_read_tokens,
            drop_percent,
            persistent_event,
            notification,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::StoreConfig;

    const NOW: i64 = 1_700_000_000_000;

    fn record(model_id: &str, table_version: &str, downgraded_at_ms: i64) -> DowngradeRecord {
        DowngradeRecord {
            provider_id: ProviderId("claude".into()),
            model_id: model_id.into(),
            capability_table_version: table_version.into(),
            capability: CAPABILITY_NAME_LOSSLESS_THINKING_SWITCH.into(),
            downgraded_at_ms,
            expected_cache_read: 10_000,
            actual_cache_read: 4_000,
        }
    }

    fn with_store(test: impl FnOnce(&Store)) {
        let dir = tempfile::tempdir().expect("temporary directory");
        let store = Store::open(StoreConfig::new(dir.path())).expect("open store");
        test(&store);
        store.shutdown().expect("close store");
    }

    fn stored(store: &Store) -> Vec<DowngradeRecord> {
        store.read_with(|conn| meta::get(conn, DOWNGRADES_KEY)).expect("read the row").unwrap_or_default()
    }

    #[test]
    fn downgrades_of_another_table_version_do_not_apply_and_leave_with_the_next_save() {
        with_store(|store| {
            save_downgrade(store, record("opus", "v1", NOW)).expect("save");
            assert!(load_downgrades(store, "v2", NOW).expect("load").is_empty());

            save_downgrade(store, record("haiku", "v2", NOW)).expect("save");
            assert_eq!(stored(store), [record("haiku", "v2", NOW)]);
        });
    }

    #[test]
    fn downgrades_end_after_seven_days_and_leave_with_the_next_save() {
        with_store(|store| {
            save_downgrade(store, record("opus", "v1", NOW)).expect("save");
            let last_ms = NOW + CAPABILITY_DOWNGRADE_TTL_MS;
            assert_eq!(load_downgrades(store, "v1", last_ms).expect("load").len(), 1);
            assert!(load_downgrades(store, "v1", last_ms + 1).expect("load").is_empty());

            save_downgrade(store, record("haiku", "v1", last_ms + 1)).expect("save");
            assert_eq!(stored(store), [record("haiku", "v1", last_ms + 1)]);
        });
    }

    #[test]
    fn saving_a_model_again_replaces_its_entry() {
        with_store(|store| {
            save_downgrade(store, record("opus", "v1", NOW)).expect("save");
            save_downgrade(store, record("opus", "v1", NOW + 1)).expect("save");
            assert_eq!(stored(store), [record("opus", "v1", NOW + 1)]);
        });
    }

    #[test]
    fn concurrent_saves_keep_every_entry() {
        with_store(|store| {
            std::thread::scope(|scope| {
                for idx in 0..8 {
                    scope.spawn(move || {
                        save_downgrade(store, record(&format!("model-{idx}"), "v1", NOW)).expect("save")
                    });
                }
            });
            assert_eq!(load_downgrades(store, "v1", NOW).expect("load").len(), 8);
        });
    }
}
