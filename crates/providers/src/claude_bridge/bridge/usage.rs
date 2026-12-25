//! Quota readings between and after turns.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::super::{apply_turn_sample, update_quota_cache, QuotaCache};
use super::ClaudeBridge;
use crate::ClaudeChannel;

impl ClaudeBridge {
    pub(in crate::claude_bridge) fn channel_quota(&self, channel: ClaudeChannel) -> &Arc<Mutex<QuotaCache>> {
        if channel == ClaudeChannel::InteractiveCli {
            &self.interactive_quota
        } else {
            &self.quota
        }
    }

    pub fn cached_usage(&self) -> Value {
        self.channel_quota(self.channel()).lock().expect("quota").reading.clone()
    }

    /// Wait (bounded) until this run no longer owns the session's bridge turn.
    /// A cancelled run finishes in the runtime at once, while its interrupt and final
    /// result frame are still in flight; a run without a live bridge turn returns immediately.
    pub async fn turn_settled(&self, session_id: &str, run_id: &str) {
        let settled = self
            .active_turns
            .lock()
            .expect("active_turns")
            .get(session_id)
            .filter(|turn| turn.run_id == run_id)
            .map(|turn| turn.settled.clone());
        if let Some(mut settled) = settled {
            // The turn task owns the sender, so its exit (even by panic) closes the channel.
            let _ = tokio::time::timeout(self.config.shutdown_timeout + Duration::from_secs(2), async {
                while settled.changed().await.is_ok() {}
            })
            .await;
        }
    }

    /// A single uncached account sample, using only an existing session's bridge.
    /// This off-path sampler never holds session state while querying the bridge.
    pub async fn sample_turn_quota(&self, session_id: &str, run_id: &str) -> Option<Value> {
        let entry = self.sessions.lock().expect("sessions").get(session_id)?.clone();
        let channel = self.channel();
        let process = {
            let state = tokio::time::timeout(Duration::from_millis(100), entry.state.lock()).await.ok()?;
            if state.process_channel != channel {
                return None;
            }
            state.process.clone()?
        };
        let value =
            process.call_rpc("usage", json!({"fresh": true, "run_id": run_id}), Duration::from_secs(2)).await.ok()?;
        apply_turn_sample(self.channel_quota(channel), &value);
        Some(value)
    }

    pub async fn refresh_usage(&self) {
        let entries: Vec<_> = self.sessions.lock().expect("sessions").values().cloned().collect();
        let channel = self.channel();
        let quota = self.channel_quota(channel);
        let process = entries.into_iter().find_map(|entry| {
            entry
                .state
                .try_lock()
                .ok()
                .filter(|g| g.process_channel == channel)
                .and_then(|g| g.process.clone())
                .filter(|p| !p.is_closed())
        });
        if let Some(p) = process {
            match p.call_rpc("usage", json!({}), Duration::from_secs(2)).await {
                Ok(value) => update_quota_cache(quota, &value),
                Err(_) => quota.lock().expect("quota").reading["stale"] = json!(true),
            }
        } else {
            quota.lock().expect("quota").reading["stale"] = json!(true);
        }
    }

    /// Refreshes the quota cache in the background, one refresh at a time. Callers read `cached_usage` right away.
    /// Single-flight background refresh of the quota cache. Callers read `cached_usage`
    /// right away instead of waiting up to the bridge RPC timeout on the request path.
    pub fn request_usage_refresh(self: &Arc<Self>) {
        struct Clear(Arc<AtomicBool>);
        impl Drop for Clear {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.usage_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let clear = Clear(Arc::clone(&self.usage_refreshing));
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _clear = clear;
            this.refresh_usage().await;
        });
    }
}
