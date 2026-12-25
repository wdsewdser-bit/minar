//! The record of a warm cache in the database: what the next process needs to keep it.

use super::*;
use harness_store::meta;

const BASELINE_KEY: &str = "cache_keepalive_baseline_v1:";

fn baseline_key(sid: &str) -> String {
    format!("{BASELINE_KEY}{sid}")
}

#[derive(Serialize, Deserialize)]
pub(super) struct DurableBaseline {
    backend: String,
    provider: String,
    model: String,
    tier: harness_types::Tier,
    thinking: harness_types::ThinkingLevel,
    pub(super) native: ClaudeCacheBaseline,
    ttl_secs: u64,
    guard: String,
    keeper: SavedKeeper,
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

    /// The session still has the conversation this record is about.
    fn describes(&self, session: &CacheKeeperSession) -> bool {
        session.guard == self.guard && session.native_id.as_deref() == Some(self.native.native_id.as_str())
    }

    /// How much longer the provider keeps the cache, if a request on this channel still reads it.
    pub(super) fn lifetime_left(
        &self,
        session: &CacheKeeperSession,
        kind: &str,
        request: &PreparedRequest,
        ttl_secs: u64,
        now_ms: i64,
    ) -> Option<Duration> {
        let same_cache = session.idle
            && self.describes(session)
            && self.backend == kind
            && self.provider == request.provider_id.as_str()
            && self.model == request.model_id
            && self.ttl_secs == ttl_secs;
        let age_ms = u64::try_from(now_ms.saturating_sub(self.keeper.started_ms)).ok()?;
        let left_ms = ttl_secs.saturating_mul(1000).checked_sub(age_ms).filter(|left| *left > 0)?;
        same_cache.then(|| Duration::from_millis(left_ms))
    }
}

/// The record of a session, and the session as it is now.
pub(super) fn load_durable(store: &Store, sid: &str) -> Option<(DurableBaseline, Option<CacheKeeperSession>)> {
    store
        .read_with(|db| {
            let Some(record) = meta::get::<DurableBaseline>(db, &baseline_key(sid))? else {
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
        let key = baseline_key(sid);
        if let Err(error) = store.write_with(move |tx, _| meta::delete(tx, &key)) {
            eprintln!("cache baseline invalidation {sid}: {error}");
        }
    }

    /// `fresh`: a real request has just used the cache. Otherwise only the state of the keeper has changed.
    pub(crate) fn save_keeper(&self, request: &PreparedRequest, keeper: SavedKeeper, fresh: bool) {
        let Some(store) = self.store() else {
            return;
        };
        let sid = request.session_id.as_str();
        let Some(entry) = self.get_provider(request.provider_id.as_str()).filter(|entry| is_claude_kind(&entry.kind))
        else {
            return;
        };
        let record = if fresh {
            self.fresh_baseline(&store, request, entry.kind, keeper)
        } else {
            load_durable(&store, sid).map(|(old, _)| DurableBaseline { keeper, ..old })
        };
        let Some(record) = record else {
            return;
        };
        let id = sid.to_owned();
        let written = store.write_with(move |tx, _| {
            let key = baseline_key(&id);
            if !fresh {
                tx.execute(
                    "UPDATE meta SET value_json=?2
                     WHERE key=?1 AND json_extract(value_json,'$.guard')=json_extract(?2,'$.guard')",
                    (key, serde_json::to_string(&record)?),
                )?;
            } else if cache_keeper_session(tx, &id, &record.backend)?.is_some_and(|session| record.describes(&session))
            {
                // Otherwise the session has gone on since the record was made.
                meta::set(tx, &key, &record)?;
            }
            Ok(())
        });
        if let Err(error) = written {
            eprintln!("cache baseline save {sid}: {error}");
        }
    }

    /// The record of the conversation that the bridge has open now, if its cache is to be kept.
    fn fresh_baseline(
        &self,
        store: &Store,
        request: &PreparedRequest,
        backend: String,
        keeper: SavedKeeper,
    ) -> Option<DurableBaseline> {
        let sid = request.session_id.as_str();
        let native = self.claude_bridge()?.cache_baseline(sid)?;
        let policy = self.keeper_policy(request);
        if !policy.enabled || policy.blocked_reason.is_some() {
            return None;
        }
        let session = store.read_with(|db| cache_keeper_session(db, sid, &backend)).ok().flatten()?;
        let record = DurableBaseline {
            backend,
            provider: request.provider_id.to_string(),
            model: request.model_id.clone(),
            tier: request.tier,
            thinking: request.thinking,
            native,
            ttl_secs: policy.ttl_secs,
            guard: session.guard.clone(),
            keeper,
        };
        record.describes(&session).then_some(record)
    }

    pub(crate) fn load_keeper(&self, sid: &str) -> Option<(PreparedRequest, SavedKeeper)> {
        let store = self.store()?;
        let (mut record, session) = load_durable(&store, sid)?;
        let session = session?;
        let request = record.request(sid);
        let policy = self.keeper_policy(&request);
        if !session.idle
            || !record.describes(&session)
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
