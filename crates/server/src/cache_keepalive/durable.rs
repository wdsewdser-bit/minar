//! The record of a warm cache in the database: what the next process needs to keep it.

use super::*;

const BASELINE_KEY: &str = "cache_keepalive_baseline_v1:";

#[derive(Serialize, Deserialize)]
pub(super) struct DurableBaseline {
    pub(super) backend: String,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) tier: harness_types::Tier,
    pub(super) thinking: harness_types::ThinkingLevel,
    pub(super) native: ClaudeCacheBaseline,
    pub(super) ttl_secs: u64,
    pub(super) guard: String,
    pub(super) keeper: SavedKeeper,
}

impl DurableBaseline {
    fn request(&self, sid: &str) -> PreparedRequest {
        PreparedRequest {
            session_id: SessionId::new(sid),
            run_id: harness_types::RunId::new(sid),
            step_id: harness_types::StepId::new(format!("{sid}:restored-claude")),
            provider_id: harness_types::ProviderId::new(&self.provider),
            model_id: self.model.clone(),
            tier: self.tier,
            thinking: self.thinking,
            quota_bucket_id: harness_types::QuotaBucketId::new("claude:weekly"),
            system_layers: Vec::new(),
            messages: Vec::new(),
            tools_schema: Value::Null,
            max_output_tokens: 0,
        }
    }
}

pub(super) fn load_durable(store: &Store, sid: &str) -> Option<(DurableBaseline, Option<CacheKeeperSession>)> {
    store
        .read_with(|db| {
            let mut query = db.prepare("SELECT value_json FROM meta WHERE key=?1")?;
            let mut rows = query.query([format!("{BASELINE_KEY}{sid}")])?;
            let raw: Option<String> = rows.next()?.map(|r| r.get(0)).transpose()?;
            let Some(record) = raw.and_then(|v| serde_json::from_str::<DurableBaseline>(&v).ok()) else {
                return Ok(None);
            };
            let session = cache_keeper_session(db, sid, &record.backend)?;
            Ok(Some((record, session)))
        })
        .ok()
        .flatten()
}

impl ProviderRegistry {
    pub(crate) fn invalidate_keeper(&self, sid: &str) {
        let Some(store) = self.store() else {
            return;
        };
        let key = format!("{BASELINE_KEY}{sid}");
        if let Err(error) = store.write_with(move |tx, _| {
            tx.execute("DELETE FROM meta WHERE key=?1", [key])?;
            Ok(())
        }) {
            eprintln!("cache baseline invalidation {sid}: {error}");
        }
    }

    pub(crate) fn save_keeper(&self, request: &PreparedRequest, keeper: SavedKeeper, fresh: bool) {
        let Some(store) = self.store() else {
            return;
        };
        let sid = request.session_id.as_str();
        let Some(entry) = self.get_provider(request.provider_id.as_str()).filter(|e| e.kind.starts_with("claude"))
        else {
            return;
        };
        let key = format!("{BASELINE_KEY}{sid}");
        let record = if fresh {
            let Some(native) = self.claude_bridge().and_then(|b| b.cache_baseline(sid)) else {
                return;
            };
            let p = self.keeper_policy(request);
            if !p.enabled || p.blocked_reason.is_some() {
                return;
            }
            let Ok(Some(session)) = store.read_with(|db| cache_keeper_session(db, sid, &entry.kind)) else {
                return;
            };
            if session.native_id.as_deref() != Some(&native.native_id) {
                return;
            }
            DurableBaseline {
                backend: entry.kind,
                provider: request.provider_id.to_string(),
                model: request.model_id.clone(),
                tier: request.tier,
                thinking: request.thinking,
                native,
                ttl_secs: p.ttl_secs,
                guard: session.guard,
                keeper,
            }
        } else {
            let Some((mut old, _)) = load_durable(&store, sid) else {
                return;
            };
            old.keeper = keeper;
            old
        };
        let sid_owned = sid.to_owned();
        if let Err(error) = store.write_with(move |tx,_| {
            if fresh && cache_keeper_session(tx, &sid_owned, &record.backend)?.is_none_or(|s| s.guard != record.guard || s.native_id.as_deref() != Some(record.native.native_id.as_str())) { return Ok(()); }
            if let Ok(raw) = serde_json::to_string(&record) {
                let sql = if fresh { "INSERT INTO meta(key,value_json) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json" }
                    else { "UPDATE meta SET value_json=?2 WHERE key=?1 AND json_extract(value_json,'$.guard')=json_extract(?2,'$.guard')" };
                tx.execute(sql, (key, raw))?;
            }
            Ok(())
        }) { eprintln!("cache baseline save {sid}: {error}"); }
    }

    pub(crate) fn load_keeper(&self, sid: &str) -> Option<(PreparedRequest, SavedKeeper)> {
        let store = self.store()?;
        let (mut record, session) = load_durable(&store, sid)?;
        let session = session?;
        let request = record.request(sid);
        let policy = self.keeper_policy(&request);
        if !session.idle
            || session.guard != record.guard
            || session.native_id.as_deref() != Some(&record.native.native_id)
            || self.get_provider(&record.provider).is_none_or(|p| p.kind != record.backend)
            || self.claude_bridge().is_none_or(|b| b.channel() != record.native.channel)
        {
            record.keeper.stop(CACHE_PREFIX_CHANGED);
        } else if policy.ttl_secs != record.ttl_secs {
            record.keeper.stop("ttl_configuration_changed");
        }
        Some((request, record.keeper))
    }

    pub(crate) fn durable_keeper_ids(&self) -> Result<Vec<(String, Option<String>)>> {
        let Some(store) = self.store() else {
            return Ok(Vec::new());
        };
        Ok(store.read_with(|db| {
            let mut q = db.prepare(
                "SELECT s.id,s.parent_session_id FROM meta m JOIN session s ON s.id=substr(m.key,?1)
              WHERE m.key >= ?2 AND m.key < ?3 AND s.state NOT IN ('deleted','archived')",
            )?;
            let rows = q.query_map((BASELINE_KEY.len() + 1, BASELINE_KEY, "cache_keepalive_baseline_v1;"), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })?)
    }
}
