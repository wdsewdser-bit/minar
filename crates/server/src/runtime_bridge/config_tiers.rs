//! 启动时把 config.json 里改过的机器档位同步进 DB。
//! Sync machine tier edits made in config.json into the DB at startup.
//!
//! DB 的 tier_binding 表只在首次启动时由 config 播种，之后 config.json 的改动会被 DB 缓存盖住
//! （8787 实测：config med=haiku，DB 仍是 sonnet，防滑坡子代理用了 sonnet）。
//! 规则：按档位比较“本次 config”与“上次已应用的 config”（没有记录时以内置默认值为基线，
//! 出厂默认值换代不算改动），只有变了的档位才覆盖 DB；界面 tier.set 改过、config 没变的档位保留。即“最后一次修改生效”。
//! The DB was only seeded once, so later config.json edits were masked. Per tier, compare the
//! current config with the last applied config (builtin defaults when unknown; a newer builtin default is no edit) and overwrite only
//! tiers that changed; tiers edited via tier.set with an unchanged config are kept.

use super::*;

const APPLIED_KEY: &str = "config_tiers_applied";
const BACKUP_KEY: &str = "config_tiers_sync_backup";

impl RuntimeService {
    /// 返回被 config 覆盖的档位 / Returns tiers overwritten from config.
    /// `shipped` lists every default ever shipped, older ones first.
    pub fn sync_config_tiers(&self, shipped: &[TierBindingInfo]) -> Result<Vec<Tier>> {
        let config = self.default_bindings.lock().expect("tiers").clone();
        let config_json = serde_json::to_string(&config)?;
        let shipped = shipped.to_vec();
        let now = auth::now_ms();
        let changed = self.store.write_with(move |tx, _| {
            let prev_json: String = tx.query_row(
                "SELECT COALESCE((SELECT value_json FROM meta WHERE key=?1),'')",
                [APPLIED_KEY],
                |r| r.get(0),
            )?;
            let prev: Vec<TierBindingInfo> = serde_json::from_str(&prev_json).unwrap_or_default();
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
                tx.execute(
                    "INSERT INTO tier_binding (
                        scope, owner_id, tier, primary_provider_id, primary_model_id,
                        default_thinking, fallback_provider_id, fallback_model_id,
                        fallback_thinking, updated_at_ms
                     ) VALUES ('machine', 'default', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(scope, owner_id, tier) DO UPDATE SET
                        primary_provider_id = excluded.primary_provider_id,
                        primary_model_id = excluded.primary_model_id,
                        default_thinking = excluded.default_thinking,
                        fallback_provider_id = excluded.fallback_provider_id,
                        fallback_model_id = excluded.fallback_model_id,
                        fallback_thinking = excluded.fallback_thinking,
                        updated_at_ms = excluded.updated_at_ms",
                    (
                        tier_to_str(b.tier),
                        b.primary.provider_id.as_str(),
                        &b.primary.model_id,
                        thinking_to_str(b.primary.default_thinking),
                        b.fallback.as_ref().map(|f| f.provider_id.as_str()),
                        b.fallback.as_ref().map(|f| f.model_id.as_str()),
                        b.fallback.as_ref().map(|f| thinking_to_str(f.default_thinking)),
                        now,
                    ),
                )?;
                changed.push(b.tier);
            }
            if !backups.is_empty() {
                let backup = format!("[{}]", backups.join(","));
                tx.execute(
                    "INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                    (BACKUP_KEY, backup),
                )?;
            }
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json",
                (APPLIED_KEY, config_json),
            )?;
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
