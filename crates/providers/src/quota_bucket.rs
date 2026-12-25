//! Which quota a request counts against.

use std::collections::VecDeque;
use std::sync::Mutex;

use harness_types::{ProviderId, QuotaBucketId};

use crate::DEEPSEEK_FREE_POOL_MODELS;

/// The bucket the request names, else the one of DeepSeek's free pool for the models in it, else the one of the
/// channel, else the one of the provider.
pub fn resolve_quota_bucket(
    provider_id: &ProviderId,
    model_id: &str,
    requested: Option<&QuotaBucketId>,
    channel_default: Option<&QuotaBucketId>,
) -> QuotaBucketId {
    let named = |bucket: Option<&QuotaBucketId>| {
        bucket.map(|bucket| bucket.as_str().trim()).filter(|name| !name.is_empty()).map(QuotaBucketId::new)
    };
    if let Some(bucket) = named(requested) {
        return bucket;
    }
    let provider = provider_id.as_str().to_ascii_lowercase();
    let model = model_id.to_ascii_lowercase();
    if provider == "deepseek" && DEEPSEEK_FREE_POOL_MODELS.contains(&model.as_str()) {
        return QuotaBucketId::new("deepseek:free_daily");
    }
    if let Some(bucket) = named(channel_default) {
        return bucket;
    }
    match provider.as_str() {
        "anthropic" => QuotaBucketId::new("anthropic:api"),
        "openai" => QuotaBucketId::new("openai:api"),
        "deepseek" => QuotaBucketId::new("deepseek:api"),
        "claude" | "claude-bridge" => QuotaBucketId::new("claude:weekly"),
        "agy" | "agy-bridge" if model.contains("4a") || model.contains("argon") => QuotaBucketId::new("agy:argon"),
        "agy" | "agy-bridge" => QuotaBucketId::new("agy:gemini"),
        other => QuotaBucketId::new(format!("{other}:default")),
    }
}

/// Remembers the bucket of a request from the moment it is written until it is sent: the payload must not name it.
#[derive(Default)]
pub(crate) struct PreparedBucketStore {
    entries: Mutex<VecDeque<(String, QuotaBucketId)>>,
}

impl PreparedBucketStore {
    const MAX_ENTRIES: usize = 1024;

    pub(crate) fn insert(&self, request_key: &str, wire_hash: &str, bucket: QuotaBucketId) {
        let key = format!("{request_key}|{wire_hash}");
        let mut entries = self.entries.lock().expect("prepared bucket store poisoned");
        entries.retain(|(known, _)| *known != key);
        if entries.len() >= Self::MAX_ENTRIES {
            entries.pop_front();
        }
        entries.push_back((key, bucket));
    }

    pub(crate) fn lookup(&self, request_key: &str, wire_hash: &str) -> Option<QuotaBucketId> {
        let key = format!("{request_key}|{wire_hash}");
        let entries = self.entries.lock().expect("prepared bucket store poisoned");
        entries.iter().find(|(known, _)| *known == key).map(|(_, bucket)| bucket.clone())
    }
}
