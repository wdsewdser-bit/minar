//! The HTTP client and the connection that is kept open ahead of a question.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::request::{AuditSink, DecisionAudit};
use super::DecisionBackend;

/// One warm-up per backend per throttle window.
pub const WARM_INTERVAL: Duration = Duration::from_secs(30);

/// Idle keep-alive outlives the warm window.
pub const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// TCP keepalive probe interval.
pub const TCP_KEEPALIVE: Duration = Duration::from_secs(60);

impl DecisionBackend {
    /// Connection pool of the decision API: 90 s idle and TCP keepalive, so that a warm connection is still there at
    /// the next turn.
    pub(super) fn http_client(&self) -> Option<reqwest::Client> {
        let mut cached = self.client.lock().expect("decision client");
        if cached.is_none() {
            *cached = build_client();
        }
        cached.clone()
    }

    /// Opens a connection to the decision API for the next decision (a cold one costs about 1 s, a warm one 0.56 s).
    /// Returns at once. The task is throttled, and does nothing if decisions are off, misconfigured or without a key.
    pub fn warm(&self) {
        let _ = self.warm_spawn();
    }

    /// Warm-up entry point whose task the tests can await.
    pub(super) fn warm_spawn(&self) -> Option<tokio::task::JoinHandle<()>> {
        let config = self.stored_config();
        // Disabled by default: a no-op.
        if (config.prefetch_backend != "gemini" && !config.early_stop && !config.auto_tier && !config.auto_tier_shadow)
            || !config.valid()
        {
            return None;
        }
        {
            let now = Instant::now();
            let mut last = self.warm_at.lock().expect("decision warm throttle");
            if last.is_some_and(|at| now.saturating_duration_since(at) < WARM_INTERVAL) {
                return None;
            }
            *last = Some(now);
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let limit = self.limit_or(Duration::from_millis(config.timeout_ms.clamp(200, 1500)));
        let lookup = self.key_lookup(config.clone());
        Some(runtime.spawn(warm_connection(
            config.endpoint,
            limit,
            lookup,
            Arc::clone(&self.client),
            Arc::clone(&self.key_cache),
            Arc::clone(&self.config_gen),
            Arc::clone(&self.sink),
        )))
    }
}

/// HTTP pool shared by warm-up and real decisions.
fn build_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE)
        .build()
        .ok()
}

/// Only asks for the root path of that host: no generation, no quota.
fn warm_url(endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    let host = url.host_str()?;
    let port = url.port().map(|port| format!(":{port}")).unwrap_or_default();
    Some(format!("{}://{host}{port}/", url.scheme()))
}

/// Warm results become audit events.
fn warm_audit(sink: &Mutex<Option<AuditSink>>, result: Value, reason: Option<String>, duration_ms: u64) {
    if let Some(sink) = sink.lock().expect("decision audit").as_ref() {
        sink(DecisionAudit {
            session_id: None,
            backend: "gemini",
            duration_ms,
            key_lookup_ms: 0,
            http_ms: duration_ms,
            result,
            fallback: false,
            reason,
            key_index: None,
            key_suffix: None,
            rotated: false,
            phase: "warm",
        });
    }
}

async fn warm_connection(
    endpoint: String,
    limit: Duration,
    lookup: impl FnOnce() -> Vec<String> + Send + 'static,
    client: Arc<Mutex<Option<reqwest::Client>>>,
    key_cache: Arc<Mutex<Option<(u64, Instant, Vec<String>)>>>,
    config_gen: Arc<std::sync::atomic::AtomicU64>,
    sink: Arc<Mutex<Option<AuditSink>>>,
) {
    use std::sync::atomic::Ordering;
    let gen = config_gen.load(Ordering::SeqCst);
    let cached = key_cache
        .lock()
        .expect("key cache")
        .as_ref()
        .filter(|(g, at, _)| *g == gen && at.elapsed() < Duration::from_secs(60))
        .map(|(_, _, keys)| keys.clone());
    let keys = match cached {
        Some(keys) => keys,
        None => {
            let keys = tokio::task::spawn_blocking(lookup).await.unwrap_or_default();
            if config_gen.load(Ordering::SeqCst) == gen {
                *key_cache.lock().expect("key cache") = Some((gen, Instant::now(), keys.clone()));
            }
            keys
        }
    };
    // No usable key means no request at all.
    if keys.is_empty() {
        return;
    }
    let Some(url) = warm_url(&endpoint) else {
        return;
    };
    let client = {
        let mut cached = client.lock().expect("decision client");
        if cached.is_none() {
            *cached = build_client();
        }
        cached.clone()
    };
    let Some(client) = client else {
        warm_audit(&sink, json!({"status":"unavailable"}), Some("The decision API cannot be reached".into()), 0);
        return;
    };
    let started = Instant::now();
    match client.head(&url).timeout(limit).send().await {
        Ok(response) => {
            let ms = started.elapsed().as_millis() as u64;
            warm_audit(&sink, json!({"status":"warm","http_status":response.status().as_u16()}), None, ms);
        }
        Err(error) => {
            let ms = started.elapsed().as_millis() as u64;
            warm_audit(
                &sink,
                json!({"status":"unavailable"}),
                Some(if error.is_timeout() {
                    "The warm-up timed out".into()
                } else {
                    "The warm-up could not connect".into()
                }),
                ms,
            );
        }
    }
}
