//! Shared RPC/HTTP error types, ingress classification, hot-deploy admission gate, and host paths.

use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use serde_json::json;
use std::{fmt, path::PathBuf, sync::Arc};

/// Shared Harness home for the server and its local CLI, independent of --data.
pub fn harness_home() -> std::io::Result<PathBuf> {
    if let Some(home) = std::env::var_os("HARNESS_HOME") {
        return Ok(home.into());
    }
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|home| PathBuf::from(home).join(".harness"))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Home unavailable; set HARNESS_HOME",
            )
        })
}

static BACKEND_BUILD_COMMIT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Register the build commit injected by the host binary (`harness-cli`).
pub fn set_backend_build_commit(commit: &'static str) {
    let _ = BACKEND_BUILD_COMMIT.set(commit);
}

/// The build commit identity reported by this server instance (defaults to `"unknown"` in tests).
pub fn backend_build_commit() -> &'static str {
    BACKEND_BUILD_COMMIT.get().copied().unwrap_or("unknown")
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Serialize)]
pub struct Error {
    pub code: i32,
    pub message: &'static str,
}

impl Error {
    pub fn rpc(code: i32, message: &'static str) -> Self {
        Self { code, message }
    }
    pub fn invalid() -> Self {
        Self::rpc(-32602, "INVALID_PARAMS")
    }
    pub fn internal() -> Self {
        Self::rpc(-32603, "INTERNAL_ERROR")
    }
    pub fn unauthenticated() -> Self {
        Self::rpc(-32001, "UNAUTHENTICATED")
    }
    pub fn forbidden() -> Self {
        Self::rpc(-32002, "FORBIDDEN")
    }
    pub fn not_found() -> Self {
        Self::rpc(-32004, "NOT_FOUND")
    }
    /// 根管理员设备（auth.key）受保护 / The root administrator device bound to auth.key is protected.
    pub fn protected() -> Self {
        Self::rpc(-32014, "LOCAL_ADMIN_PROTECTED")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for Error {}

impl From<harness_store::StoreError> for Error {
    fn from(e: harness_store::StoreError) -> Self {
        if matches!(e, harness_store::StoreError::SessionBusy { .. }) {
            return Self::rpc(-32006, "SESSION_BUSY");
        }
        let code = e.rpc_code();
        Self::rpc(code.code(), code.name())
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::invalid()
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        if self.message == "HOT_DEPLOY_DRAINING" {
            return draining_response();
        }
        let status = match self.code {
            -32001 => StatusCode::UNAUTHORIZED,
            -32002 => StatusCode::FORBIDDEN,
            -32004 => StatusCode::NOT_FOUND,
            -32602 => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(json!({"error": self}))).into_response()
    }
}

/// 请求入口分类，随请求扩展传给处理器 / Ingress classification carried in request extensions.
#[derive(Clone, Copy)]
pub struct Ingress {
    pub lan: bool,
}

/// Admission for external requests at the *final* rendezvous only. A permit
/// spans an in-flight mutation so a settings change cannot cross the snapshot.
///
/// A permit must cover only the short write that has to be exclusive with the
/// snapshot. Never hold one while reading a request body, waiting for a turn,
/// a hot drain or a stream: `close()` waits for every permit, so a long-held one
/// stalls the whole rendezvous. Each permit is recorded (label + start time) so a
/// stalled drain can name the holders.
#[derive(Default, Clone)]
pub struct HotWriteGate {
    pub closed: Arc<std::sync::atomic::AtomicBool>,
    writers: Arc<tokio::sync::RwLock<()>>,
    reopened: Arc<tokio::sync::Notify>,
    inflight: Arc<std::sync::Mutex<std::collections::HashMap<u64, (String, std::time::Instant)>>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    wait_ms: Arc<std::sync::atomic::AtomicU64>,
}

/// Read permit that unregisters itself from the in-flight table on drop.
pub struct HotPermit {
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
    id: u64,
    inflight: Arc<std::sync::Mutex<std::collections::HashMap<u64, (String, std::time::Instant)>>>,
}

impl Drop for HotPermit {
    fn drop(&mut self) {
        if let Ok(mut m) = self.inflight.lock() {
            m.remove(&self.id);
        }
    }
}

tokio::task_local! {
    /// True while an RPC handler runs under an ingress permit; such a handler must not wait for a hot drain.
    pub static HOLDS_HOT_PERMIT: bool;
}

const HOT_ADMIT_WAIT_MS: u64 = 30_000;

fn draining_error() -> Error {
    Error::rpc(-32006, "HOT_DEPLOY_DRAINING")
}

/// 503 with Retry-After and a recognisable body so clients can back off and retry.
pub fn draining_response() -> Response {
    let mut response = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error":{"code":-32006,"message":"HOT_DEPLOY_DRAINING","data":{"code_name":"HOT_DEPLOY_DRAINING"}}})),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("5"));
    response
}

impl HotWriteGate {
    /// Immediate admission: fails at once while closed (background probes, never user requests).
    pub async fn enter(&self) -> Result<HotPermit> {
        self.try_enter("internal".into()).await
    }

    async fn try_enter(&self, label: String) -> Result<HotPermit> {
        use std::sync::atomic::Ordering;
        if self.closed.load(Ordering::Acquire) {
            return Err(draining_error());
        }
        let guard = self.writers.clone().read_owned().await;
        if self.closed.load(Ordering::Acquire) {
            return Err(draining_error());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.inflight
            .lock()
            .unwrap()
            .insert(id, (label, std::time::Instant::now()));
        Ok(HotPermit {
            _guard: guard,
            id,
            inflight: self.inflight.clone(),
        })
    }

    /// Admission for external requests. While closed this waits (holding NO permit, so it
    /// cannot stall `close()`) for `reopen()`, up to a bound, then reports HOT_DEPLOY_DRAINING.
    pub async fn admit(&self, label: String) -> Result<HotPermit> {
        use std::sync::atomic::Ordering;
        let wait = match self.wait_ms.load(Ordering::Relaxed) {
            0 => HOT_ADMIT_WAIT_MS,
            n => n,
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(wait);
        loop {
            let notified = self.reopened.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match tokio::time::timeout_at(deadline, self.try_enter(label.clone())).await {
                Ok(Ok(permit)) => return Ok(permit),
                Ok(Err(_)) => {}
                Err(_) => return Err(draining_error()),
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(draining_error());
            }
        }
    }

    pub fn set_max_wait(&self, wait: std::time::Duration) {
        self.wait_ms.store(
            wait.as_millis().max(1) as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub async fn close(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Release);
        drop(self.writers.write().await);
    }

    pub fn reopen(&self) {
        self.closed
            .store(false, std::sync::atomic::Ordering::Release);
        self.reopened.notify_waiters();
    }

    /// Oldest-first description of permits not yet released, at most `max` entries.
    pub fn inflight_report(&self, max: usize) -> String {
        let m = self.inflight.lock().unwrap();
        let mut items: Vec<_> = m.values().collect();
        items.sort_by_key(|(_, t)| *t);
        let mut parts: Vec<String> = items
            .iter()
            .take(max)
            .map(|(l, t)| format!("{l} held {}s", t.elapsed().as_secs()))
            .collect();
        if items.len() > max {
            parts.push(format!("(+{} more)", items.len() - max));
        }
        if parts.is_empty() {
            "none".into()
        } else {
            parts.join("; ")
        }
    }
}

pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::internal())?
}
