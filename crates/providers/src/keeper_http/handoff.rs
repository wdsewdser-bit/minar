//! Which run reads which keeper stream, so that a new server process can take it over.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use harness_types::ProviderError;
use serde::{Deserialize, Serialize};

use super::protocol::{KeeperHttpClient, NativeDecoderSpec};
use crate::stream::RetryBudget;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NativeStreamHandoff {
    pub stream_id: String,
    pub cut_offset: u64,
    pub head_received: bool,
    pub idle_timeout_ms: u64,
    pub decoder: NativeDecoderSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_spec: Option<RetryBudget>,
}

/// Tracks active keeper-hosted native streams per session so hot-deploy pre-drain can fence,
/// preserve, or resume them cleanly.
#[derive(Clone)]
struct TrackedNativeStream {
    run_id: String,
    stream_id: Arc<Mutex<String>>,
    preserved: Arc<AtomicBool>,
    client: Arc<dyn KeeperHttpClient>,
}

#[derive(Default)]
pub struct NativeStreamTracker {
    active: Mutex<HashMap<String, TrackedNativeStream>>,
}

impl NativeStreamTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        session_id: String,
        run_id: String,
        stream_id: Arc<Mutex<String>>,
        preserved: Arc<AtomicBool>,
        client: Arc<dyn KeeperHttpClient>,
    ) {
        self.active.lock().unwrap().insert(session_id, TrackedNativeStream { run_id, stream_id, preserved, client });
    }

    pub fn unregister(&self, session_id: &str, stream_id_slot: &Arc<Mutex<String>>) {
        let mut map = self.active.lock().unwrap();
        if map.get(session_id).is_some_and(|entry| Arc::ptr_eq(&entry.stream_id, stream_id_slot)) {
            map.remove(session_id);
        }
    }

    pub fn active_stream_for(&self, session_id: &str) -> Option<(String, Arc<dyn KeeperHttpClient>)> {
        let map = self.active.lock().unwrap();
        let entry = map.get(session_id)?;
        let sid = entry.stream_id.lock().unwrap().clone();
        if sid.is_empty() {
            return None;
        }
        Some((sid, Arc::clone(&entry.client)))
    }

    pub fn active_sessions(&self) -> Vec<(String, String, String, Arc<dyn KeeperHttpClient>)> {
        let map = self.active.lock().unwrap();
        map.iter()
            .filter_map(|(session_id, entry)| {
                let stream_id = entry.stream_id.lock().unwrap().clone();
                if stream_id.is_empty() {
                    return None;
                }
                Some((session_id.clone(), entry.run_id.clone(), stream_id, Arc::clone(&entry.client)))
            })
            .collect()
    }

    pub fn has_active_session(&self, session_id: &str) -> bool {
        self.active_stream_for(session_id).is_some()
    }

    pub fn preserve_session(&self, session_id: &str) -> bool {
        if let Some(entry) = self.active.lock().unwrap().get(session_id) {
            entry.preserved.store(true, Ordering::Release);
            true
        } else {
            false
        }
    }

    pub async fn fence_session(&self, session_id: &str, deploy_id: u64) -> Result<bool, ProviderError> {
        let Some((stream_id, client)) = self.active_stream_for(session_id) else {
            return Ok(false);
        };
        client.fence(stream_id, deploy_id).await
    }

    pub async fn resume_session(&self, session_id: &str, deploy_id: u64) {
        if let Some((stream_id, client)) = self.active_stream_for(session_id) {
            let _ = client.resume(stream_id, deploy_id).await;
        }
    }

    pub async fn resume_all(&self, deploy_id: u64) {
        let items: Vec<(String, Arc<dyn KeeperHttpClient>)> = {
            let map = self.active.lock().unwrap();
            map.values()
                .filter_map(|e| {
                    let sid = e.stream_id.lock().unwrap().clone();
                    (!sid.is_empty()).then(|| (sid, Arc::clone(&e.client)))
                })
                .collect()
        };
        for (stream_id, client) in items {
            let _ = client.resume(stream_id, deploy_id).await;
        }
    }
}

#[derive(Clone)]
pub struct NativeStreamContext {
    pub session_id: String,
    pub run_id: String,
    pub client: Arc<dyn KeeperHttpClient>,
    pub tracker: Arc<NativeStreamTracker>,
    pub agy_gen_id: Option<String>,
}

tokio::task_local! {
    static ACTIVE_NATIVE_STREAM_CONTEXT: NativeStreamContext;
}

pub async fn with_native_stream_context<F: Future>(ctx: NativeStreamContext, fut: F) -> F::Output {
    ACTIVE_NATIVE_STREAM_CONTEXT.scope(ctx, fut).await
}

pub fn current_native_stream_context() -> Option<NativeStreamContext> {
    ACTIVE_NATIVE_STREAM_CONTEXT.try_with(Clone::clone).ok()
}
