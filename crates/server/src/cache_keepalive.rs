//! Shared server-owned cache protection settings and isolated provider requests.
use crate::{auth::Device, runtime_bridge::ProviderRegistry, Error, Result};
use futures_util::StreamExt;
use harness_providers::claude_bridge::{ClaudeCacheBaseline, CACHE_PREFIX_CHANGED};
use harness_providers::{BoxFuture, CapabilityTable, ModelStream, RequestProvider};
use harness_runtime::cache_keepalive::{
    default_ttl_secs, threshold_secs, Keeper, Policy, Probe, SavedKeeper, Settings,
};
use harness_store::{
    queries::{cache_keeper_session, CacheKeeperSession},
    Store,
};
use harness_types::{
    is_agy_kind, is_claude_kind, ModelEvent, PreparedRequest, ProviderError, SessionId, TokenUsage, WireRequest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

mod child;
mod durable;
mod policy;
mod probe;
mod wire;

pub(crate) use wire::set_wire_ttl;

#[derive(Clone)]
pub(crate) struct ParentTurnSnapshot {
    pub provider_id: String,
    pub model_id: String,
    pub tier: harness_types::Tier,
    pub thinking: harness_types::ThinkingLevel,
    pub system_layers: Vec<String>,
    pub tools_schema: Value,
    pub sealed_at_ms: i64,
    pub supports_fork: bool,
    pub fallback_reason: Option<String>,
    pub supports_effort: bool,
    /// The tool catalog the turn of the parent sent to the Claude bridge; none for other channels.
    pub catalog: Option<crate::bridge_mcp::PinnedBridgeCatalog>,
}

#[derive(Clone)]
pub(crate) struct ChildBaseline {
    pub request: PreparedRequest,
    pub started: tokio::time::Instant,
    pub usage: Option<TokenUsage>,
    request_usage: bool,
}

// Identity of the exact in-memory adapter that prepared the wire. It is never
// serialized, and carries no credential or endpoint metadata.
#[derive(Default)]
pub(crate) struct ProviderRegistration {
    revoked: CancellationToken,
    admission: Mutex<()>,
}

/// Nothing the server could send now would read the cache.
fn prefix_changed() -> ProviderError {
    ProviderError::CapabilityUnsupported { capability: CACHE_PREFIX_CHANGED.into() }
}

impl ProviderRegistration {
    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.is_cancelled()
    }

    pub(crate) fn revoke(&self) {
        let _admission = self.admission.lock().expect("keeper admission");
        self.revoked.cancel();
    }

    fn start(
        &self,
        provider: &dyn RequestProvider,
        wire: WireRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<BoxFuture<std::result::Result<ModelStream, ProviderError>>, ProviderError> {
        // Linearize admission with revocation. Never hold the lock while
        // polling the provider future or consuming the stream.
        let _admission = self.admission.lock().expect("keeper admission");
        if self.is_revoked() {
            return Err(prefix_changed());
        }
        Ok(provider.start(wire, cancel))
    }
}

#[derive(Clone)]
pub(crate) struct NativeBaseline {
    registration: Arc<ProviderRegistration>,
    wire: WireRequest,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) hot_probes: crate::HotWriteGate,
    pub parents: Mutex<HashMap<String, ParentTurnSnapshot>>,
    pub children: Mutex<HashMap<String, ChildBaseline>>,
    pub child_parents: Mutex<HashMap<String, String>>,
    /// Running subagents whose quota wrap-up notice is being delivered right now.
    pub child_notices: Mutex<HashSet<String>>,
    pub child_tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    pub child_task_gens: Mutex<HashMap<String, u64>>,
    pub settings: Mutex<Settings>,
    pub native: Mutex<HashMap<String, NativeBaseline>>,
    pub status: Mutex<HashMap<String, Value>>,
    pub subagents: Mutex<HashMap<String, usize>>,
    pub active_subagents: Mutex<HashSet<String>>,
}

impl State {
    pub(crate) fn remember_native(&self, sid: String, registration: Arc<ProviderRegistration>, wire: WireRequest) {
        // Insertion happens under the same lock as eviction. A late real
        // response from a revoked adapter cannot recreate its baseline.
        let mut native = self.native.lock().expect("cache native");
        if !registration.is_revoked() {
            native.insert(sid, NativeBaseline { registration, wire });
        }
    }

    pub(crate) fn evict_native_provider(&self, id: &str) {
        self.native.lock().expect("cache native").retain(|_, baseline| baseline.wire.provider_id.as_str() != id);
    }
}
