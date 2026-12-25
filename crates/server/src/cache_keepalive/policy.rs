//! The settings of the user, and what they mean for one model and one session.

use super::*;

/// How long past a quota wake the keeper still treats the session as waiting.
const QUOTA_WAKE_GRACE_MS: i64 = 300_000;

impl ProviderRegistry {
    pub fn cache_keepalive_get(&self) -> Value {
        json!({"config":self.cache_keepalive.settings.lock().expect("cache settings").clone()})
    }

    pub fn cache_keepalive_set(&self, device: &Device, params: Value) -> Result<Value> {
        device.require(harness_types::DeviceScope::Manage)?;
        let mut guard = self.cache_keepalive.settings.lock().expect("cache settings");
        let mut value = serde_json::to_value(&*guard)?;
        for (k, v) in params["config"].as_object().ok_or_else(Error::invalid)? {
            if value.get(k).is_none() {
                return Err(Error::invalid());
            }
            value[k] = v.clone();
        }
        let config: Settings = serde_json::from_value(value)?;
        if let Err(msg) = config.validate() {
            return Err(Error::rpc(-32602, msg));
        }
        let saved = config.clone();
        self.store()
            .ok_or_else(Error::internal)?
            .write_with(move |tx, _| harness_store::meta::set(tx, "cache_keepalive_settings", &saved))?;
        *guard = config;
        drop(guard);
        Ok(self.cache_keepalive_get())
    }

    /// How long the provider keeps the prompt cache of this model.
    pub(crate) fn effective_cache_ttl_secs(&self, provider_id: &str, model_id: &str) -> u64 {
        self.model_policy(&self.capability_table(), provider_id, model_id).ttl_secs
    }

    pub(crate) fn keeper_policy(&self, req: &PreparedRequest) -> Policy {
        self.keeper_policy_with(&self.capability_table(), req)
    }

    pub(crate) fn keeper_policy_with(&self, table: &CapabilityTable, req: &PreparedRequest) -> Policy {
        self.model_policy(table, req.provider_id.as_str(), &req.model_id)
    }

    fn model_policy(&self, table: &CapabilityTable, provider_id: &str, model_id: &str) -> Policy {
        let entry = self.get_provider(provider_id);
        let kind = entry.as_ref().map(|e| e.kind.as_str()).unwrap_or("unknown");
        let channel = self.channel_of(kind, None);
        let claude = channel.is_claude();
        let breakpoints = entry
            .as_ref()
            .and_then(|e| e.provider.as_ref())
            .map(|provider| provider.capabilities())
            .filter(|capabilities| capabilities.supports_explicit_cache_breakpoints);
        let table_ttl =
            table.resolve(provider_id, kind, model_id).map(|e| e.default_cache_ttl_secs()).filter(|&t| t > 0);
        let one_hour =
            [breakpoints.as_ref().map(|c| c.cache_ttl_secs), table_ttl].into_iter().flatten().find(|&ttl| ttl == 3600);
        let mut p = self.cache_keepalive.settings.lock().expect("cache settings").resolve(
            provider_id,
            model_id,
            channel,
            table_ttl.or(one_hour),
        );
        if claude && harness_providers::claude_bridge::claude_api_key_mode() {
            p.ttl_secs = 300;
            p.ttl_source = "api_key".into();
        }
        if channel == ChannelKind::ChatGpt {
            p.cache_metrics_note = Some(
                "cache_read can only be checked if the provider returns cached_tokens; without them a hit cannot be confirmed. cache_write is not reported, so its cost is not known"
                    .into(),
            );
        }
        if channel.is_agy() {
            p.enabled = false;
            p.blocked_reason = Some("AGY has no proven way to keep the cache warm without adding to the conversation, so keep-alive is off; no questions are added to the session".into());
        }
        // The Anthropic protocol has two lifetimes, five minutes and one hour.
        let two_lifetimes = claude || breakpoints.is_some();
        let unsupported = two_lifetimes && !matches!(p.ttl_secs, 0 | 300 | 3600);
        if claude && unsupported {
            p.blocked_reason = Some("The Claude SDK only takes a TTL of 5m or 1h".into());
        }
        if channel == ChannelKind::ClaudeInteractive {
            p.enabled = false;
            p.blocked_reason =
                Some("The interactive Claude CLI has no proven keep-alive on a fork, so it is off".into());
        }
        if breakpoints.is_some() && unsupported {
            p.blocked_reason = Some("Anthropic cache_control only takes a TTL of 5m or 1h".into());
        }
        // Off disables protection, not the provider's normal prompt cache. Unsupported
        // wire TTLs also retain the real provider default while the keeper stays blocked.
        if p.ttl_secs == 0 || unsupported {
            p.ttl_secs = table_ttl
                .filter(|ttl| !two_lifetimes || matches!(ttl, 300 | 3600))
                .or(one_hour)
                .unwrap_or_else(|| channel.default_cache_ttl_secs());
            p.ttl_source = "default".into();
            if p.interval_secs < 30 || p.interval_secs >= p.ttl_secs {
                p.interval_secs = threshold_secs(p.ttl_secs);
                p.interval_source = "auto".into();
            }
        }
        p
    }

    /// 订阅通道且会话有待唤醒 quota_wait 时，返回距唤醒（重置+90s）的秒数；按量通道恒为 None。
    /// Seconds until the session's pending subscription quota wake; always None for metered API providers.
    pub(crate) fn keeper_quota_wake(&self, req: &PreparedRequest) -> Option<u64> {
        let id = req.session_id.as_str();
        let parent = self.cache_keepalive.child_parents.lock().expect("child parents").get(id).cloned();
        match parent {
            Some(parent) => self.keeper_wake_secs(
                req.provider_id.as_str(),
                self.child_quota_wake_at_ms(id, &parent, req.provider_id.as_str(), &req.model_id),
                crate::runtime_bridge::CHILD_HOLD_GRACE_MS,
            ),
            None => self.keeper_quota_wake_for(req.provider_id.as_str(), id),
        }
    }

    /// 子代理是否要为额度重置保留缓存（即使它是后台派发的）。
    /// Whether a finished child's cache must be held for a quota reset, even for a background dispatch.
    pub(crate) fn child_quota_held(&self, id: &str) -> bool {
        let request = self.cache_keepalive.children.lock().expect("children").get(id).map(|b| b.request.clone());
        request.is_some_and(|req| self.keeper_quota_wake(&req).is_some())
    }

    pub(crate) fn keeper_quota_wake_for(&self, provider: &str, sid: &str) -> Option<u64> {
        self.keeper_wake_secs(provider, self.quota_wake_at_ms(sid), QUOTA_WAKE_GRACE_MS)
    }

    fn keeper_wake_secs(&self, provider: &str, wake: Option<i64>, grace_ms: i64) -> Option<u64> {
        if self.channel(provider, None)?.quota_source() == QuotaSource::Metered {
            return None;
        }
        let wake = wake?;
        let now = self.clock.now_ms();
        // An overdue wait that was never released (account switch, paused wakes) must not exempt forever.
        if now > wake.saturating_add(grace_ms) {
            return None;
        }
        Some((wake.saturating_sub(self.clock.now_ms()).max(0) as u64).div_ceil(1000))
    }
}
