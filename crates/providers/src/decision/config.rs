//! What the owner can set, and the keys in use.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{key_store, user_env};

pub const ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/decisions";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DecisionConfig {
    pub api_key_env: String,
    pub api_keys_encrypted: Vec<String>,
    pub endpoint: String,
    pub model: String,
    pub timeout_ms: u64,
    pub prefetch_backend: String,
    pub prefetch_threshold: f64,
    pub relevance_threshold: f64,
    pub max_files: usize,
    /// Who looks for context before a turn: `agent` is a read-only subagent at a low level (default), `local` a
    /// deterministic grep, `low` the decision model.
    pub prefetch_mode: String,
    /// Time limit of that subagent in milliseconds (30000 by default).
    pub prefetch_subagent_timeout_ms: u64,
    /// Old fields of the range lookup, still read from old configurations.
    pub prefetch_locate: String,
    /// Opt-in PREFETCH-NEXT; cost gate can be disabled for controlled fault probes.
    pub prefetch_next: bool,
    /// Automatically continue one prematurely ended turn; independent of prefetch, opt-in.
    pub early_stop: bool,
    /// Opt-in; joins the one pre-turn prefetch decision, even without source files.
    pub auto_tier: bool,
    pub auto_tier_mode: harness_types::auto_tier::AutoTierMode,
    pub auto_tier_shadow: bool,
    pub tier_upgrade_threshold: f64,
    pub tier_downgrade_threshold: f64,
    pub tier_slump_protection_turns: u8,
    /// 0 = upgrades only; 2..10 = identical consecutive downgrade suggestions.
    pub tier_downgrade_confirmations: u8,
    pub early_stop_threshold: f64,
    /// End-of-turn only; never increases the pre-turn prefetch deadline.
    pub early_stop_timeout_ms: u64,
    pub prefetch_cost_gate: bool,
    pub prefetch_prices: BTreeMap<String, crate::prefetch_cost::TokenPrices>,
    pub prefetch_auto_off_window: usize,
    pub prefetch_auto_off_since_gseq: u64,
    pub prefetch_auto_off: Option<PrefetchAutoOffStatus>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrefetchAutoOffStatus {
    pub active: bool,
    pub window: usize,
    pub samples: usize,
    pub covered: usize,
    pub redundant: usize,
    pub miss: usize,
    pub net: i64,
    pub at_ms: i64,
    pub reason: String,
}

impl Default for DecisionConfig {
    fn default() -> Self {
        Self {
            api_key_env: "GEMINI_API_KEY".into(),
            api_keys_encrypted: Vec::new(),
            endpoint: ENDPOINT.into(),
            model: "gemini-decision-1".into(),
            timeout_ms: 2000,
            prefetch_backend: "low".into(),
            prefetch_threshold: 0.5,
            relevance_threshold: 0.5,
            max_files: 4,
            prefetch_mode: "agent".into(),
            prefetch_subagent_timeout_ms: 30_000,
            prefetch_locate: "local".into(),
            auto_tier: false,
            auto_tier_mode: Default::default(),
            auto_tier_shadow: false,
            tier_upgrade_threshold: 0.6,
            tier_downgrade_threshold: 0.85,
            tier_slump_protection_turns: 3,
            tier_downgrade_confirmations: 2,
            early_stop: false,
            early_stop_threshold: harness_types::early_stop::DEFAULT_THRESHOLD,
            early_stop_timeout_ms: 6000,
            prefetch_next: false,
            prefetch_cost_gate: true,
            prefetch_prices: crate::prefetch_cost::default_prices(),
            prefetch_auto_off_window: 50,
            prefetch_auto_off_since_gseq: 0,
            prefetch_auto_off: None,
        }
    }
}

impl DecisionConfig {
    pub fn valid(&self) -> bool {
        let Ok(url) = reqwest::Url::parse(&self.endpoint) else {
            return false;
        };
        let safe_url = (url.scheme() == "https"
            || (url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none();
        safe_url
            && self.api_key_env.len() <= 128
            && self.api_key_env.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && self.model == "gemini-decision-1"
            && (100..=3000).contains(&self.timeout_ms)
            && matches!(self.prefetch_backend.as_str(), "low" | "gemini")
            && self.prefetch_threshold.is_finite()
            && (0.0..=1.0).contains(&self.prefetch_threshold)
            && self.tier_upgrade_threshold.is_finite()
            && (0.0..=1.0).contains(&self.tier_upgrade_threshold)
            && self.tier_downgrade_threshold.is_finite()
            && (self.tier_upgrade_threshold..=1.0).contains(&self.tier_downgrade_threshold)
            && self.tier_slump_protection_turns <= 20
            && (self.tier_downgrade_confirmations == 0 || (2..=10).contains(&self.tier_downgrade_confirmations))
            && harness_types::early_stop::valid_threshold(self.early_stop_threshold)
            && (100..=8000).contains(&self.early_stop_timeout_ms)
            && self.relevance_threshold.is_finite()
            && (0.0..=1.0).contains(&self.relevance_threshold)
            && (1..=16).contains(&self.max_files)
            && matches!(self.prefetch_mode.as_str(), "agent" | "local" | "low")
            && (100..=120_000).contains(&self.prefetch_subagent_timeout_ms)
            && matches!(self.prefetch_locate.as_str(), "local" | "low")
            && self.prefetch_prices.len() <= 128
            && self.prefetch_prices.iter().all(|(k, v)| k.len() <= 256 && v.valid())
            && self.prefetch_auto_off_window <= 500
            && self.api_keys_encrypted.len() <= 32
    }
    /// The saved keys, then those in the environment of the user, each key once.
    pub(super) fn keys(&self) -> Vec<String> {
        let mut keys = self.saved_keys();
        keys.extend(user_env::saved_keys(self.key_prefix()));
        if keys.is_empty() {
            keys = self.process_keys();
        }
        unique(keys)
    }
    /// The keys that are encrypted in the settings.
    pub(super) fn saved_keys(&self) -> Vec<String> {
        let readable = self.api_keys_encrypted.iter().filter_map(|encrypted| key_store::decrypt(encrypted).ok());
        readable.map(|key| key.trim().to_owned()).filter(|key| !key.is_empty()).collect()
    }
    fn key_prefix(&self) -> &str {
        if self.api_key_env.is_empty() {
            "GEMINI_API_KEY"
        } else {
            &self.api_key_env
        }
    }
    /// The keys in the environment of this process: `NAME`, `NAME_2` to `NAME_32`.
    pub fn process_keys(&self) -> Vec<String> {
        user_env::process_keys(self.key_prefix())
    }
}

pub(super) fn unique(mut keys: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    keys.retain(|key| seen.insert(blake3::hash(key.as_bytes()).to_hex().to_string()));
    keys
}
