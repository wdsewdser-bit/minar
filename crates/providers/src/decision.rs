//! Shared optional typed decision backend. Callers own fallback policy; never log credentials or response bodies.

mod config;
mod connection;
mod questions;
mod request;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{key_store, user_env};
use config::unique;
use request::AuditSink;

pub use config::{DecisionConfig, PrefetchAutoOffStatus, ENDPOINT};
pub use connection::{POOL_IDLE_TIMEOUT, TCP_KEEPALIVE, WARM_INTERVAL};
pub use questions::{
    early_stop_input, effort_question, tier_question, TurnDecision, EARLY_STOP_FINAL_CHARS, EARLY_STOP_INSTRUCTIONS,
    EARLY_STOP_USER_CHARS,
};
pub use request::{next_pacific_midnight_ms, DecisionAudit};

#[derive(Clone, Debug, PartialEq)]
pub enum DecisionResult<T> {
    Available(T),
    Unavailable(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KeyState {
    pub exhausted_until_ms: i64,
    pub cooldown_until_ms: i64,
}

pub type KeyStates = BTreeMap<String, KeyState>;

type StateSink = Arc<dyn Fn(&KeyStates) -> Result<(), String> + Send + Sync>;

type KeySource = Arc<dyn Fn(&DecisionConfig) -> Vec<String> + Send + Sync>;

type ModelPriceSource = Arc<dyn Fn() -> BTreeMap<String, crate::prefetch_cost::TokenPrices> + Send + Sync>;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Default)]
pub struct DecisionBackend {
    config: Mutex<DecisionConfig>,
    model_price_source: Mutex<Option<ModelPriceSource>>,
    reason: Mutex<Option<String>>,
    sink: Arc<Mutex<Option<AuditSink>>>,
    states: Mutex<KeyStates>,
    state_sink: Mutex<Option<StateSink>>,
    key_cache: Arc<Mutex<Option<(u64, Instant, Vec<String>)>>>,
    config_gen: Arc<std::sync::atomic::AtomicU64>,
    key_refreshing: Arc<std::sync::atomic::AtomicBool>,
    client: Arc<Mutex<Option<reqwest::Client>>>,
    warm_at: Arc<Mutex<Option<Instant>>>,
    key_source: Mutex<Option<KeySource>>,
    request_limit: Mutex<Option<Duration>>,
}

impl DecisionBackend {
    /// Asks `source` for the keys that are not in the settings, not the environment of the user.
    pub fn set_key_source(&self, source: KeySource) {
        *self.key_source.lock().expect("key source") = Some(source);
    }

    /// Replaces the time limits of every request. For tests: an answer that has to come may take as long as a busy
    /// machine needs.
    pub fn set_request_limit(&self, limit: Duration) {
        *self.request_limit.lock().expect("request limit") = Some(limit);
    }

    fn limit_or(&self, limit: Duration) -> Duration {
        self.request_limit.lock().expect("request limit").unwrap_or(limit)
    }

    /// The lookup starts PowerShell on Windows (about 300 ms): run it on a blocking thread.
    fn key_lookup(&self, config: DecisionConfig) -> impl FnOnce() -> Vec<String> + Send + 'static {
        let source = self.key_source.lock().expect("key source").clone();
        move || match source {
            Some(source) => unique([config.saved_keys(), source(&config)].concat()),
            None => config.keys(),
        }
    }

    pub fn stored_config(&self) -> DecisionConfig {
        self.config.lock().expect("decision config").clone()
    }

    pub fn set_model_price_source(&self, source: ModelPriceSource) {
        *self.model_price_source.lock().expect("model prices") = Some(source);
    }

    pub fn config(&self) -> DecisionConfig {
        let mut config = self.stored_config();
        let source = self.model_price_source.lock().expect("model prices").clone();
        if let Some(source) = source {
            // Legacy decision prices stay configurable. The resolved model layers
            // provide effective prices without writing them back into that config.
            config.prefetch_prices.extend(source());
        }
        config
    }

    pub fn configure(&self, config: DecisionConfig) {
        let should_warm = (config.prefetch_backend == "gemini" || config.early_stop) && config.valid();
        let lookup = self.key_lookup(config.clone());
        let endpoint_changed = {
            let mut guard = self.config.lock().expect("decision config");
            let changed = guard.endpoint != config.endpoint;
            *guard = config;
            changed
        };
        if endpoint_changed {
            self.states.lock().expect("key states").clear();
        }
        *self.reason.lock().expect("decision status") = None;
        let gen = self.config_gen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        *self.key_cache.lock().expect("key cache") = None;
        if should_warm {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                let cache = Arc::clone(&self.key_cache);
                let gen_ref = Arc::clone(&self.config_gen);
                rt.spawn_blocking(move || {
                    let keys = lookup();
                    if gen_ref.load(std::sync::atomic::Ordering::SeqCst) == gen {
                        *cache.lock().expect("key cache") = Some((gen, Instant::now(), keys));
                    }
                });
            }
        }
    }

    fn cached_keys(&self) -> Option<Vec<String>> {
        let gen = self.config_gen.load(std::sync::atomic::Ordering::SeqCst);
        self.key_cache
            .lock()
            .expect("key cache")
            .as_ref()
            .filter(|(g, at, _)| *g == gen && at.elapsed() < Duration::from_secs(60))
            .map(|(_, _, keys)| keys.clone())
    }

    /// An expired key of the same configuration is used once more while it is read again in the background: reading it
    /// starts PowerShell (about 300 ms), which every turn after a minute of silence used to wait for.
    fn stale_keys_refreshing(&self, config: &DecisionConfig) -> Option<Vec<String>> {
        use std::sync::atomic::Ordering;
        let gen = self.config_gen.load(Ordering::SeqCst);
        let keys = self
            .key_cache
            .lock()
            .expect("key cache")
            .as_ref()
            .filter(|(g, _, _)| *g == gen)
            .map(|(_, _, keys)| keys.clone())?;
        if !self.key_refreshing.swap(true, Ordering::SeqCst) {
            let (cache, gen_ref, flag, lookup) = (
                Arc::clone(&self.key_cache),
                Arc::clone(&self.config_gen),
                Arc::clone(&self.key_refreshing),
                self.key_lookup(config.clone()),
            );
            match tokio::runtime::Handle::try_current() {
                Ok(rt) => {
                    rt.spawn_blocking(move || {
                        let keys = lookup();
                        if gen_ref.load(Ordering::SeqCst) == gen {
                            *cache.lock().expect("key cache") = Some((gen, Instant::now(), keys));
                        }
                        flag.store(false, Ordering::SeqCst);
                    });
                }
                Err(_) => flag.store(false, Ordering::SeqCst),
            }
        }
        Some(keys)
    }

    pub fn public_state(&self) -> Value {
        let config = self.config();
        let gen = self.config_gen.load(std::sync::atomic::Ordering::SeqCst);
        let keys = self.cached_keys().unwrap_or_else(|| {
            let keys = self.key_lookup(config.clone())();
            if self.config_gen.load(std::sync::atomic::Ordering::SeqCst) == gen {
                *self.key_cache.lock().expect("key cache") = Some((gen, Instant::now(), keys.clone()));
            }
            keys
        });
        let configured = !keys.is_empty();
        let now = now_ms();
        let states = self.states.lock().expect("key states");
        let key_status:Vec<_>=keys.iter().enumerate().map(|(i,key)|{let fingerprint=blake3::hash(key.as_bytes()).to_hex().to_string();let state=states.get(&fingerprint).cloned().unwrap_or_default();
            json!({"index":i+1,"suffix":key.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>(),"status":if state.exhausted_until_ms>now{"used up for today"}else if state.cooldown_until_ms>now{"cooling down"}else{"available"},"exhausted_until_ms":state.exhausted_until_ms,"cooldown_until_ms":state.cooldown_until_ms})}).collect();
        let saved_keys:Vec<_>=config.api_keys_encrypted.iter().map(|cipher|json!({"key_id":format!("saved:{}",blake3::hash(cipher.as_bytes()).to_hex()),"source":"saved","suffix":key_store::decrypt(cipher).ok().map(|s|s.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>())})).collect();
        let environment_keys: Vec<_> = user_env::key_names(&config.api_key_env)
            .into_iter()
            .map(|name| json!({"key_id":format!("env:{name}"),"source":"environment","name":name}))
            .collect();
        json!({"saved_keys":saved_keys,"environment_keys":environment_keys,"api_key_env":config.api_key_env,"prefetch_backend":config.prefetch_backend,
            "prefetch_threshold":config.prefetch_threshold,"relevance_threshold":config.relevance_threshold,
            "max_files":config.max_files,"timeout_ms":config.timeout_ms,"prefetch_mode":config.prefetch_mode,"prefetch_subagent_timeout_ms":config.prefetch_subagent_timeout_ms,"prefetch_locate":config.prefetch_locate,"prefetch_next":config.prefetch_next,"auto_tier":config.auto_tier,"auto_tier_mode":config.auto_tier_mode,"auto_tier_shadow":config.auto_tier_shadow,"tier_upgrade_threshold":config.tier_upgrade_threshold,"tier_downgrade_threshold":config.tier_downgrade_threshold,"tier_slump_protection_turns":config.tier_slump_protection_turns,"tier_downgrade_confirmations":config.tier_downgrade_confirmations,"early_stop":config.early_stop,"early_stop_threshold":config.early_stop_threshold,"early_stop_timeout_ms":config.early_stop_timeout_ms,"prefetch_cost_gate":config.prefetch_cost_gate,"prefetch_prices":config.prefetch_prices,"prefetch_auto_off_window":config.prefetch_auto_off_window,"prefetch_auto_off":config.prefetch_auto_off,"configured":configured,"keys":key_status,
            "reason":self.reason.lock().expect("decision status").clone().or_else(||(!configured).then(||"No key: the decision API is not set up".into()))})
    }

    pub fn set_key_state_store(&self, states: KeyStates, sink: StateSink) {
        *self.states.lock().expect("key states") = states;
        *self.state_sink.lock().expect("state sink") = Some(sink);
    }

    /// The database is written without the state lock, which every request and the settings page need. The copy is made
    /// under the sink lock, so a slow save cannot put an older state over a newer one.
    fn remember_key_state(&self, fingerprint: String, state: KeyState) -> Result<(), String> {
        self.states.lock().expect("key states").insert(fingerprint, state);
        let sink = self.state_sink.lock().expect("state sink");
        let Some(save) = sink.as_ref() else { return Ok(()) };
        let states = self.states.lock().expect("key states").clone();
        save(&states)
    }

    pub fn set_audit_sink(&self, sink: AuditSink) {
        *self.sink.lock().expect("decision audit") = Some(sink);
    }
}

#[cfg(test)]
mod tests;
