//! Brings tier edits made in config.json into the database at startup.
//!
//! The database gets its tiers from config.json only on the first start, so a later edit of the file had no effect.
//! Each tier of the file is compared with the one applied last. Without a record the built-in defaults stand in for it,
//! and a newer built-in default is no edit. Only a tier that changed in the file replaces the stored one, so a tier
//! chosen in the web UI stays as long as the file says the same: the last edit wins.

use super::*;
use harness_store::meta;

const APPLIED_KEY: &str = "config_tiers_applied";
const BACKUP_KEY: &str = "config_tiers_sync_backup";

impl RuntimeService {
    /// Returns the tiers taken over from the file.
    /// `shipped` lists every default ever shipped, older ones first.
    pub fn sync_config_tiers(&self, shipped: &[TierBindingInfo]) -> Result<Vec<Tier>> {
        let config = self.default_bindings.lock().expect("tiers").clone();
        let config_json = serde_json::to_string(&config)?;
        let shipped = shipped.to_vec();
        let now = auth::now_ms();
        let changed = self.store.write_with(move |tx, _| {
            let prev: Vec<TierBindingInfo> =
                meta::get_raw(tx, APPLIED_KEY)?.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default();
            let release = |b: &TierBindingInfo| shipped.iter().position(|s| s == b);
            let mut changed = Vec::new();
            let mut backups = Vec::new();
            for b in &config {
                let applied = prev.iter().find(|p| p.tier == b.tier);
                let upgraded = release(b).is_some_and(|new| {
                    applied.is_none_or(|a| release(a).is_some_and(|old| old < new))
                });
                if applied == Some(b) || upgraded {
                    continue;
                }
                let old: String = tx.query_row(
                    "SELECT COALESCE((SELECT json_object('tier',tier,'primary_provider_id',primary_provider_id,'primary_model_id',primary_model_id,'default_thinking',default_thinking,'fallback_provider_id',fallback_provider_id,'fallback_model_id',fallback_model_id,'fallback_thinking',fallback_thinking) FROM tier_binding WHERE scope='machine' AND owner_id='default' AND tier=?1),'null')",
                    [tier_to_str(b.tier)],
                    |r| r.get(0),
                )?;
                backups.push(old);
                session_settings::write_tier_in_tx(tx, "machine", "default", b, now)?;
                changed.push(b.tier);
            }
            if !backups.is_empty() {
                let backup = format!("[{}]", backups.join(","));
                meta::set_raw(tx, BACKUP_KEY, &backup)?;
            }
            meta::set_raw(tx, APPLIED_KEY, &config_json)?;
            Ok(changed)
        })?;
        Ok(changed)
    }

    /// Machine tiers that name a provider nobody configured, for example one deleted since.
    pub fn tiers_without_provider(&self) -> Result<Vec<(Tier, String)>> {
        let tiers = self.load_tier_config("startup", Tier::Low, None)?.tier_bindings;
        let targets = tiers.into_iter().flat_map(|b| {
            let tier = b.tier;
            std::iter::once(b.primary).chain(b.fallback).map(move |t| (tier, t.provider_id.to_string()))
        });
        Ok(targets.filter(|(_, id)| !self.registry.provider_exists(id)).collect())
    }
}
