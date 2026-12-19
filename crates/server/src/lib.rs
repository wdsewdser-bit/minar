//! W06/W16a：回环监听 + 可选局域网入口的认证 RPC 服务 / W06/W16a: authenticated RPC service on loopback plus an optional LAN ingress.
pub mod agy_mcp;
pub mod image_resolver;
pub mod attachments;
pub mod auth;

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

mod chatgpt;
mod codex_companion;
mod usage;
mod message_projection;
mod prefetch_contract;
#[cfg(test)]
mod ui2_csp_tests {
    #[test] fn ui2_csp_adds_only_image_sources(){assert_eq!(super::CSP_HEADER,"default-src 'self'; img-src 'self' blob: data:; script-src 'self'; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'");}
}
pub mod lan;
pub mod replay;
pub mod rpc;
pub mod runtime_bridge;
pub mod prefetch_outcome;
pub mod provider_catalog;
mod decision_settings;
mod cache_keepalive;
mod mcp_settings;
use auth::{Allowlist, Auth};
use axum::{
    extract::{DefaultBodyLimit, Extension, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use harness_store::Store;
use replay::Dispatcher;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fmt, path::{Component, Path, PathBuf}, sync::Arc};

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
        if self.message=="HOT_DEPLOY_DRAINING" { return draining_response(); }
        let status = match self.code {
            -32001 => StatusCode::UNAUTHORIZED,
            -32002 => StatusCode::FORBIDDEN,
            -32004 => StatusCode::NOT_FOUND,
            -32602 => StatusCode::BAD_REQUEST,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(json!({"error":self}))).into_response()
    }
}

/// 由局域网监听器插入的标记：真实入口，而非客户端可伪造的头 / Marker inserted by the LAN listener, never by a client header.
#[derive(Clone, Copy)]
struct LanIngress;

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
    closed: Arc<std::sync::atomic::AtomicBool>,
    writers: Arc<tokio::sync::RwLock<()>>,
    reopened: Arc<tokio::sync::Notify>,
    inflight: Arc<std::sync::Mutex<std::collections::HashMap<u64,(String,std::time::Instant)>>>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    wait_ms: Arc<std::sync::atomic::AtomicU64>,
}
/// Read permit that unregisters itself from the in-flight table on drop.
pub struct HotPermit {
    _guard: tokio::sync::OwnedRwLockReadGuard<()>,
    id: u64,
    inflight: Arc<std::sync::Mutex<std::collections::HashMap<u64,(String,std::time::Instant)>>>,
}
impl Drop for HotPermit {
    fn drop(&mut self) {
        if let Ok(mut m)=self.inflight.lock() { m.remove(&self.id); }
    }
}
tokio::task_local! {
    /// True while an RPC handler runs under an ingress permit; such a handler must not wait for a hot drain.
    pub(crate) static HOLDS_HOT_PERMIT: bool;
}
const HOT_ADMIT_WAIT_MS: u64 = 30_000;
fn draining_error() -> Error { Error::rpc(-32006,"HOT_DEPLOY_DRAINING") }
/// 503 with Retry-After and a recognisable body so clients can back off and retry.
fn draining_response() -> Response {
    let mut response=(StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error":{"code":-32006,"message":"HOT_DEPLOY_DRAINING","data":{"code_name":"HOT_DEPLOY_DRAINING"}}}))).into_response();
    response.headers_mut().insert(header::RETRY_AFTER, header::HeaderValue::from_static("5"));
    response
}
impl HotWriteGate {
    /// Immediate admission: fails at once while closed (background probes, never user requests).
    pub async fn enter(&self) -> Result<HotPermit> { self.try_enter("internal".into()).await }
    async fn try_enter(&self, label: String) -> Result<HotPermit> {
        use std::sync::atomic::Ordering;
        if self.closed.load(Ordering::Acquire) {return Err(draining_error())}
        let guard=self.writers.clone().read_owned().await;
        if self.closed.load(Ordering::Acquire) {return Err(draining_error())}
        let id=self.next_id.fetch_add(1,Ordering::Relaxed);
        self.inflight.lock().unwrap().insert(id,(label,std::time::Instant::now()));
        Ok(HotPermit{_guard:guard,id,inflight:self.inflight.clone()})
    }
    /// Admission for external requests. While closed this waits (holding NO permit, so it
    /// cannot stall `close()`) for `reopen()`, up to a bound, then reports HOT_DEPLOY_DRAINING.
    pub async fn admit(&self, label: String) -> Result<HotPermit> {
        use std::sync::atomic::Ordering;
        let wait=match self.wait_ms.load(Ordering::Relaxed){0=>HOT_ADMIT_WAIT_MS,n=>n};
        let deadline=tokio::time::Instant::now()+std::time::Duration::from_millis(wait);
        loop {
            let notified=self.reopened.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match tokio::time::timeout_at(deadline,self.try_enter(label.clone())).await {
                Ok(Ok(permit))=>return Ok(permit),
                Ok(Err(_))=>{}
                Err(_)=>return Err(draining_error()),
            }
            if tokio::time::timeout_at(deadline,notified).await.is_err() {return Err(draining_error())}
        }
    }
    pub fn set_max_wait(&self, wait: std::time::Duration) {
        self.wait_ms.store(wait.as_millis().max(1) as u64,std::sync::atomic::Ordering::Relaxed);
    }
    pub async fn close(&self) {
        self.closed.store(true,std::sync::atomic::Ordering::Release);
        drop(self.writers.write().await);
    }
    pub fn reopen(&self) {
        self.closed.store(false,std::sync::atomic::Ordering::Release);
        self.reopened.notify_waiters();
    }
    /// Oldest-first description of permits not yet released, at most `max` entries.
    pub fn inflight_report(&self, max: usize) -> String {
        let m=self.inflight.lock().unwrap();
        let mut items:Vec<_>=m.values().collect();
        items.sort_by_key(|(_,t)|*t);
        let mut parts:Vec<String>=items.iter().take(max).map(|(l,t)|format!("{l} held {}s",t.elapsed().as_secs())).collect();
        if items.len()>max {parts.push(format!("(+{} more)",items.len()-max));}
        if parts.is_empty() {"none".into()} else {parts.join("; ")}
    }
}

mod web_release;

#[derive(Clone)]
pub struct Server {
    hot_ingress: Option<HotWriteGate>,
    codex_companion: Option<codex_companion::Companion>,
    pub(crate) store: Store,
    pub auth: Auth,
    pub dispatcher: Dispatcher,
    pub allowlist: Allowlist,
    pub rpc: Arc<rpc::RpcService>,
    rpc_read_slots: Arc<tokio::sync::Semaphore>,
    pub runtime: Option<Arc<runtime_bridge::RuntimeService>>,
    pub web_dist: Option<PathBuf>,
    web_overlay: Option<web_release::WebOverlay>,
    lan_entries: Arc<std::sync::RwLock<Vec<Option<String>>>>,
}
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(|_| Error::internal())?
}

impl Server {
    pub fn with_hot_write_gate(mut self, gate:HotWriteGate)->Self { self.hot_ingress=Some(gate); self }
    pub fn new(store: Store, allowlist: Allowlist) -> Result<Self> {
        store.expire_attachments(auth::now_ms())?;
        let dispatcher = Dispatcher::new(store.clone())?;
        Self::with_dispatcher(store, allowlist, dispatcher)
    }
    /// Hot attach must neither expire rows nor bootstrap auth/epoch.
    pub fn new_hot(store: Store, allowlist: Allowlist) -> Result<Self> {
        let dispatcher = Dispatcher::new_hot(store.clone())?;
        Self::with_dispatcher(store, allowlist, dispatcher)
    }
    fn with_dispatcher(store: Store, allowlist: Allowlist, dispatcher: Dispatcher) -> Result<Self> {
        let auth = Auth::new(store.clone());
        // Cap parallel reads below the pool size; other traffic shares the pool.
        let rpc_read_slots = Arc::new(tokio::sync::Semaphore::new(Self::rpc_read_slot_count(&store)));
        Ok(Self {
            hot_ingress:None,
            codex_companion: None,
            store,
            rpc: Arc::new(rpc::RpcService::new()),
            rpc_read_slots,
            auth,
            dispatcher,
            allowlist,
            runtime: None,
            web_dist: None,
            web_overlay: None,
            lan_entries: Arc::new(std::sync::RwLock::new(Vec::new())),
        })
    }
    /// The read concurrency budget shared by all WebSocket connections.
    pub fn rpc_read_slots(&self) -> &tokio::sync::Semaphore {
        &self.rpc_read_slots
    }
    fn rpc_read_slot_count(store: &Store) -> usize {
        store.read_pool_size().saturating_sub(1).max(1)
    }

    /// 仅从已绑定监听器生成手机链接，保留配置顺序 / Build phone links only from bound listeners, in configuration order.
    fn phone_pair_info(&self, code: &str, expires: i64) -> serde_json::Value {
        let entries = self.lan_entries.read().expect("LAN entry lock");
        let base = entries.iter().flatten().next();
        let pair_url = base.map(|base| format!("{base}/#p={}", code.replace('-', "")));
        json!({"code":code,"pair_url":pair_url,"lan_url":base,"phone_entry_ready":base.is_some(),"phone_entry_reason":if base.is_some(){"手机需在同一可信 LAN 或 VPN / Use the same trusted LAN or VPN"}else{"未开启局域网监听或配置的网卡尚未就绪。电脑可继续使用。下次启动加 --lan 或 --lan-address <本机私网IP> --save-lan；网卡晚到会自动重试。勿开放公网端口。/ LAN is disabled or the interface is not ready. Desktop still works. Next start: --lan or --lan-address <private-IP> --save-lan; late interfaces retry automatically. Never expose a public port."},"expires_at_ms":expires})
    }
    fn register_lan_listener(&self, index: usize, listener: &tokio::net::TcpListener) -> std::io::Result<()> {
        let base = format!("http://{}", listener.local_addr()?);
        self.lan_entries.write().expect("LAN entry lock")[index] = Some(base);
        Ok(())
    }
    /// 挂载已装配的运行时服务 / Attach wired runtime service.
    pub fn with_runtime(mut self, runtime: Arc<runtime_bridge::RuntimeService>) -> Self {
        self.runtime = Some(runtime);
        self
    }
    /// Opt-in host file; constructing this handle does not spawn a companion.
    pub fn with_codex_companion(mut self, home: &Path, script: PathBuf) -> Self {
        self.codex_companion = Some(codex_companion::Companion::new(home, script));
        self
    }
    /// 配置静态前端目录（web/dist）/ Configure static web/dist directory.
    pub fn with_web_dist(mut self, web_dist: PathBuf) -> Self {
        self.web_dist = Some(web_dist);
        self
    }
    /// WebOnly is enabled only by the managed launch path. The instance id is
    /// deliberately not persisted or transferred during a full hot deployment.
    pub fn with_web_overlay(mut self, home: &Path, port: u16) -> Result<Self> {
        self.web_overlay = Some(web_release::WebOverlay::new(home, port)?);
        Ok(self)
    }

    async fn serving_web_dist(&self) -> Option<PathBuf> {
        if let Some(overlay) = &self.web_overlay {
            if let Some(dist) = overlay.current_dist().await {
                return Some(dist);
            }
        }
        self.web_dist.clone()
    }

    /// 回环入口路由 / Loopback ingress router.
    pub fn router(self) -> Router {
        self.router_with(false)
    }
    /// 局域网入口路由：标记真实远程入口，主密钥在此永不生效 / LAN ingress: marks a real remote ingress where the master key never works.
    pub fn router_lan(self) -> Router {
        self.router_with(true)
    }
    fn router_with(self, lan: bool) -> Router {
        let local_routes = if lan { Router::new() } else { Router::new().route("/auth/local/cli", post(local_cli))
            .route("/api/local/codex-persistent", post(codex_companion::handle).layer(DefaultBodyLimit::max(64 * 1024))) };
        let router = Router::new().merge(local_routes)
            .route("/healthz", get(healthz))
            .route("/", get(index))
            .route("/{*path}", get(static_asset))
            .route("/rpc", get(rpc::upgrade))
            .route("/api/turn/interrupt", post(rpc::interrupt_http).layer(DefaultBodyLimit::max(8 * 1024)))
            .route("/api/sessions/{session}/attachments/upload/{name}", post(attachments::upload).layer(DefaultBodyLimit::max(harness_store::attachments::MAX_FILE_BYTES)))
            .route("/api/sessions/{session}/attachments/{id}", get(attachments::download))
            .route("/auth/pair/consume", post(consume))
            .route("/auth/local/consume", post(consume_local))
            .route("/auth/local/browser", post(local_browser))
            .route("/auth/session", get(session))
            .route("/auth/logout", post(logout))
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .layer(middleware::from_fn_with_state(self.clone(), boundary))
            .with_state(self);
        if lan {
            // 最外层插入入口标记 / Outermost layer so the boundary sees the marker.
            router.layer(Extension(LanIngress))
        } else {
            router
        }
    }
    /// 监听器由本方法创建，调用者不能传入公网 socket / The listener is created here; public sockets cannot be supplied.
    pub async fn serve(
        self,
        port: u16,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        self.serve_on(port, Vec::new(), |_| {}, std::future::ready(Ok(())), || {}, shutdown).await
    }
    /// 在回环之外额外监听局域网地址；局域网地址必须是私网 IPv4 / Additionally listen on explicit private LAN addresses.
    pub async fn serve_lan(
        self,
        port: u16,
        lan: Vec<std::net::SocketAddr>,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        self.serve_on(port, lan, |_| {}, std::future::ready(Ok(())), || {}, shutdown).await
    }
    /// 回环绑定成功后才启动浏览器 / Open the browser only after loopback has bound.
    pub async fn serve_lan_ready(
        self, port: u16, lan: Vec<std::net::SocketAddr>, ready: impl FnOnce() + Send + 'static,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        self.serve_on(port, lan, |_| {}, std::future::ready(Ok(())), ready, shutdown).await
    }
    /// Reserve loopback, then wait for the keeper's GO before serving HTTP or
    /// starting automation. The caller owns pre-GO runtime hydration and MCP.
    pub async fn serve_lan_after_go(
        self,
        port: u16,
        lan: Vec<std::net::SocketAddr>,
        bound: impl FnOnce(std::net::SocketAddr) + Send + 'static,
        go: impl std::future::Future<Output = std::io::Result<()>> + Send + 'static,
        ready: impl FnOnce() + Send + 'static,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        self.serve_on(port, lan, bound, go, ready, shutdown).await
    }

    async fn serve_on(
        self,
        port: u16,
        lan: Vec<std::net::SocketAddr>,
        bound: impl FnOnce(std::net::SocketAddr) + Send + 'static,
        go: impl std::future::Future<Output = std::io::Result<()>> + Send + 'static,
        ready: impl FnOnce() + Send + 'static,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        for addr in &lan {
            if addr.ip().is_loopback() || !lan::is_private_lan_host(&addr.ip().to_string()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "LAN listener must be a private IPv4 address",
                ));
            }
        }
        let loopback = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        bound(loopback.local_addr()?);
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            result = go => result?,
            _ = &mut shutdown => return Ok(()),
        }
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let mut tasks = Vec::new();
        #[cfg(any(windows, target_os = "linux"))]
        {
            let root = self.store.root_dir().to_owned();
            // Cleanup is scoped to this data directory and never runs before hot GO.
            let reap = |root: &std::path::Path| {
                if let Err(error) = harness_tools::reap_background(root) {
                    eprintln!("background TTL cleanup failed: {error}");
                }
            };
            reap(&root);
            let mut reaper_stop = stop_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = reaper_stop.wait_for(|stop| *stop) => return Ok(()),
                        _ = tick.tick() => reap(&root),
                    }
                }
            }));
        }
        if let Some(runtime) = self.runtime.clone() {
            let scheduler = runtime.clone();
            let scheduler_stop = stop_rx.clone();
            tasks.push(tokio::spawn(async move {
                scheduler.run_makefun(scheduler_stop).await;
                Ok(())
            }));
            let quota_stop = stop_rx.clone();
            tasks.push(tokio::spawn(async move {
                runtime.run_quota_automation(quota_stop).await;
                Ok(())
            }));
        }
        let router = self.clone().router();
        let mut local_stop = stop_rx.clone();
        tasks.push(tokio::spawn(async move {
            axum::serve(loopback, router).with_graceful_shutdown(async move {
                let _ = local_stop.wait_for(|stop| *stop).await;
            }).await
        }));
        *self.lan_entries.write().expect("LAN entry lock") = vec![None; lan.len()];
        for (index, addr) in lan.into_iter().enumerate() {
            let server = self.clone();
            let mut stop_rx = stop_rx.clone();
            tasks.push(tokio::spawn(async move {
                let Some(listener) = lan::bind_when_available(addr, &mut stop_rx).await else { return Ok(()); };
                server.register_lan_listener(index, &listener)?;
                let base = format!("http://{}", listener.local_addr()?);
                eprintln!("Harness LAN entry / 手机入口: {base}");
                if let Ok(actor) = server.auth.local_admin() {
                    if let Ok((code, _)) = server.auth.create_pair_short(&actor, vec![harness_types::DeviceScope::Read, harness_types::DeviceScope::Send, harness_types::DeviceScope::Approve, harness_types::DeviceScope::Exec], 120, auth::now_ms()) {
                        eprintln!("Phone pairing / 手机配对 (120s, one use): {base}/#p={code}");
                    }
                }
                let router = server.clone().router_lan();
                let result = axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        let _ = stop_rx.wait_for(|stop| *stop).await;
                    })
                    .await;
                server.lan_entries.write().expect("LAN entry lock")[index] = None;
                result
            }));
        }
        ready();
        shutdown.await;
        let _ = stop.send(true);
        let mut result = Ok(());
        for task in tasks {
            match task.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if result.is_ok() {
                        result = Err(e);
                    }
                }
                Err(_) => {}
            }
        }
        if let Some(runtime) = &self.runtime { runtime.close_background_sessions(); }
        result
    }
}
#[cfg(test)]
mod pairing_entry_tests;
#[cfg(test)]
mod hot_go_tests;
#[cfg(test)]
mod hot_admission_tests;

/// Handlers that admit themselves (around only the write that must not cross the snapshot).
fn self_admitted(path: &str) -> bool {
    path=="/api/turn/interrupt" || path=="/api/local/codex-persistent"
        || (path.starts_with("/api/sessions/") && path.contains("/attachments/upload/"))
}

async fn boundary(State(server): State<Server>, mut request: Request, next: Next) -> Response {
    if let Err(e) = server.allowlist.check(request.headers()) {
        return auth::rejection_response(request.method(), request.uri().path(), request.headers(), e);
    }
    // 入口分类来自监听器层，不来自任何客户端头 / Ingress class comes from the listener layer, never from headers.
    let lan = request.extensions().get::<LanIngress>().is_some();
    let ingress = Ingress { lan };
    request.extensions_mut().insert(ingress);
    if request.uri().query().is_some() {
        return Error::invalid().into_response();
    }
    let _write = if let Some(gate)=&server.hot_ingress {
        // GET /auth/session and /rpc may renew a cookie after the handler. /rpc only holds the
        // permit for the upgrade itself; frames are admitted per call in rpc::registry.
        // Routes in `self_admitted` take the permit around their own short write: holding it here
        // would span the body upload, and a nested enter would deadlock behind a pending close().
        let path=request.uri().path();
        if !self_admitted(path) && (request.method()==axum::http::Method::POST || matches!(path,"/auth/session"|"/rpc")) {
            match gate.admit(format!("{} {}",request.method(),path)).await {Ok(permit)=>Some(permit),Err(_)=>return draining_response()}
        }else{None}
    }else{None};
    let renew_headers = matches!(request.uri().path(), "/auth/session" | "/rpc").then(|| request.headers().clone());
    let asset = request.uri().path().starts_with("/assets/");
    let mut response = next.run(request).await;
    if response.status().is_success() || response.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(headers) = renew_headers {
            let auth = server.auth.clone();
            let renewal_headers = headers.clone();
            if let Ok(Some(token)) = blocking(move || auth.renew_cookie(&renewal_headers, ingress, auth::now_ms())).await {
                if let Ok(value) = session_cookie(&headers, &token, headers.get("origin").or_else(|| headers.get("referer")).and_then(|o| o.to_str().ok()).is_some_and(|o| o.starts_with("https://"))) {
                    response.headers_mut().insert(header::SET_COOKIE, value);
                }
            }
        }
    }
    // 带内容哈希的前端资源可长期缓存，其余一律不缓存 / Content-hashed web assets are immutable; nothing else is cached.
    let cache = if asset && response.status() == StatusCode::OK { "public, max-age=31536000, immutable" } else { "no-store" };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(cache),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}
const CSP_HEADER: &str = "default-src 'self'; img-src 'self' blob: data:; script-src 'self'; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

static BACKEND_BUILD_COMMIT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Register the build commit injected by the host binary (`harness-cli`).
pub fn set_backend_build_commit(commit: &'static str) {
    let _ = BACKEND_BUILD_COMMIT.set(commit);
}

/// The build commit identity reported by this server instance (defaults to `"unknown"` in tests).
pub fn backend_build_commit() -> &'static str {
    BACKEND_BUILD_COMMIT.get().copied().unwrap_or("unknown")
}

async fn healthz(State(server): State<Server>) -> Json<Value> {
    let mut body = json!({
        "ok": true,
        "protocol_major": 1,
        "backend_commit": backend_build_commit(),
    });
    if let Some(dist) = server.serving_web_dist().await {
        if let Some(commit) = web_release::build_commit(&dist).await {
            body["frontend_commit"] = json!(commit);
        }
    }
    if let Some(overlay) = &server.web_overlay {
        body["frontend_overlay_id"] = json!(overlay.id);
    }
    if let Some(warnings) = server
        .runtime
        .as_ref()
        .map(|rt| rt.startup_warnings())
        .filter(|w| !w.is_empty())
    {
        body["warnings"] = json!(warnings);
    }
    Json(body)
}

async fn index(State(server): State<Server>) -> Response {
    if let Some(dist) = server.serving_web_dist().await {
        let index_path = dist.join("index.html");
        if let Ok(bytes) = tokio::fs::read(&index_path).await {
            return (
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CONTENT_SECURITY_POLICY, CSP_HEADER),
                ],
                bytes,
            )
                .into_response();
        }
    }
    ([(header::CONTENT_TYPE,"text/html; charset=utf-8"),(header::CONTENT_SECURITY_POLICY,"default-src 'self'; img-src 'self' blob: data:; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'")],"<!doctype html><html><title>Harness</title><body>Harness RPC v1</body></html>").into_response()
}

async fn static_asset(
    State(server): State<Server>,
    axum::extract::Path(path): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Response {
    // Nothing to serve: stay a plain 404, whatever the path looks like.
    if server.web_dist.is_none() && server.web_overlay.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let rel = Path::new(&path);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let selected = if rel.starts_with("assets") {
        // A page fetched just before a WebOnly switch may still request a
        // hashed chunk afterwards. Keep hashed chunks from this brain's
        // overlays available, alongside the release's original assets.
        let mut selected = None;
        if let Some(overlay) = &server.web_overlay {
            selected = web_release::asset_in(&overlay.root.join("assets"), rel.strip_prefix("assets").unwrap()).await;
        }
        if selected.is_none() {
            if let Some(dist) = &server.web_dist {
                selected = web_release::asset_in(dist, rel).await;
            }
        }
        selected
    } else if let Some(dist) = server.serving_web_dist().await {
        web_release::asset_in(&dist, rel).await
    } else {
        None
    };
    let Some((base, canonical)) = selected else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // 构建时预压缩的同名 .gz 优先 / Prefer the .gz sibling produced at build time.
    let gzip = accepts_gzip(&headers);
    let packed = if gzip {
        let mut name = canonical.clone().into_os_string();
        name.push(".gz");
        match tokio::fs::canonicalize(name).await {
            Ok(p) if p.starts_with(&base) => tokio::fs::read(p).await.ok(),
            _ => None,
        }
    } else {
        None
    };
    let encoded = packed.is_some();
    let Ok(bytes) = (match packed { Some(bytes) => Ok(bytes), None => tokio::fs::read(&canonical).await }) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mime = match canonical.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    };
    let mut response = (
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_SECURITY_POLICY, CSP_HEADER),
            (header::VARY, "accept-encoding"),
        ],
        bytes,
    )
        .into_response();
    if encoded {
        response.headers_mut().insert(header::CONTENT_ENCODING, header::HeaderValue::from_static("gzip"));
    }
    response
}
fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers.get_all(header::ACCEPT_ENCODING).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|part| {
        let mut fields = part.split(';').map(str::trim);
        fields.next().is_some_and(|name| name.eq_ignore_ascii_case("gzip"))
            && !fields.any(|q| q.strip_prefix("q=").and_then(|q| q.parse::<f32>().ok()) == Some(0.0))
    })
}
fn session_cookie(headers: &HeaderMap, token: &str, secure: bool) -> Result<header::HeaderValue> {
    let name = auth::cookie_name(headers)?;
    let secure = if secure { "; Secure" } else { "" };
    format!("{name}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{secure}", auth::COOKIE_MAX_AGE)
        .parse().map_err(|_| Error::internal())
}
fn local_browser_response(headers: &HeaderMap, grant: auth::PairGrant, token: &str, browser: &str) -> Result<Response> {
    let secure = auth::single(headers, "origin")?.is_some_and(|o| o.starts_with("https://"));
    let mut response = Json(grant).into_response();
    response.headers_mut().insert(header::SET_COOKIE, session_cookie(headers, token, secure)?);
    response.headers_mut().append(header::SET_COOKIE,
        format!("{}={browser}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}", auth::browser_cookie_name(headers)?, auth::COOKIE_MAX_AGE, if secure { "; Secure" } else { "" })
            .parse().map_err(|_| Error::internal())?);
    Ok(response)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LocalConsume { token: String }
/// Native local login is never exposed by the LAN router and never trusts forwarding headers.
async fn local_cli(
    State(server): State<Server>, Extension(ingress): Extension<Ingress>, headers: HeaderMap,
) -> Result<Response> {
    let host = auth::single(&headers, "host")?.ok_or_else(Error::forbidden)?;
    let local_origin = format!("http://{host}");
    let origin = auth::single(&headers, "origin")?;
    if ingress.lan || !server.allowlist.local_origin_allowed(origin.unwrap_or(&local_origin), host) {
        return Err(Error::forbidden());
    }
    // Origin-less native calls are allowed; browser requests still need same-origin evidence.
    if auth::single(&headers, "sec-fetch-site")?.is_some_and(|s| s != "same-origin" && s != "none") {
        return Err(Error::forbidden());
    }
    let (mut grant, token) = server.auth.login_local_cli(auth::now_ms())?;
    grant.token = Some(token);
    Ok(Json(grant).into_response())
}
async fn local_browser(
    State(server): State<Server>, Extension(ingress): Extension<Ingress>, headers: HeaderMap,
) -> Result<Response> {
    let origin = auth::single(&headers, "origin")?.ok_or_else(Error::forbidden)?;
    let host = auth::single(&headers, "host")?.ok_or_else(Error::forbidden)?;
    if ingress.lan || !server.allowlist.local_origin_allowed(origin, host) { return Err(Error::forbidden()); }
    let browser = auth::browser_cookie(&headers)?;
    let (grant, token, browser) = server.auth.login_local_browser(browser.as_deref(), auth::now_ms())?;
    local_browser_response(&headers, grant, &token, &browser)
}
async fn consume_local(
    State(server): State<Server>,
    Extension(ingress): Extension<Ingress>,
    headers: HeaderMap,
    input: std::result::Result<Json<LocalConsume>, axum::extract::rejection::JsonRejection>,
) -> Result<Response> {
    // JSON 拒绝信息也不反射客户端秘密 / Even JSON rejection errors must not reflect client secrets.
    let Json(input) = input.map_err(|_| Error::invalid())?;
    let origin = server.allowlist.check(&headers)?;
    let local = !ingress.lan && origin.as_deref().is_some_and(auth::is_loopback_origin);
    let browser = auth::browser_cookie(&headers)?;
    let (grant, token, browser) = server.auth.consume_local_login(&input.token, local, browser.as_deref(), auth::now_ms())?;
    local_browser_response(&headers, grant, &token, &browser)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Consume {
    code_or_token: String,
    label: String,
    client_kind: String,
}
async fn consume(
    State(server): State<Server>,
    ingress: Option<Extension<Ingress>>,
    headers: HeaderMap,
    Json(input): Json<Consume>,
) -> Result<Response> {
    let origin = server.allowlist.check(&headers)?;
    // 主密钥只在真实回环入口 + 回环 Origin 下生效；局域网入口一律先配对 / Master key only on a real loopback ingress with a loopback Origin.
    let lan = ingress.map(|Extension(i)| i.lan).unwrap_or(false);
    let local = !lan && origin.as_deref().is_some_and(auth::is_loopback_origin);
    if input.client_kind == "web" && origin.is_none() {
        return Err(Error::forbidden());
    }
    if input.client_kind == "native" && origin.is_some() {
        return Err(Error::forbidden());
    }
    // 无 Origin 原生配对仍必须提供一次性码；主密钥不经 HTTP 返回 / Native pairing needs a one-shot code; the master key is never returned over HTTP.
    let (mut grant, token) = tokio::task::spawn_blocking(move || {
        server.auth.consume_at_ingress(
            &input.code_or_token,
            &input.label,
            &input.client_kind,
            local,
            !lan,
            auth::now_ms(),
        )
    })
    .await
    .map_err(|_| Error::internal())??;
    let mut response;
    if let Some(o) = origin {
        response = Json(grant).into_response();
        response.headers_mut().insert(header::SET_COOKIE, session_cookie(&headers, &token, o.starts_with("https://"))?);
    } else {
        grant.token = Some(token);
        response = Json(grant).into_response();
    }
    Ok(response)
}
async fn session(
    State(server): State<Server>,
    Extension(ingress): Extension<Ingress>,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    server.allowlist.check_session_get(&headers)?;
    blocking(move || {
        let device = server.auth.cookie_session(&headers, ingress, auth::now_ms())?;
        Ok(Json(json!({"device_id":device.id,"scopes":device.scopes,"csrf_token":server.auth.csrf(&device)})))
    }).await
}
async fn logout(
    State(server): State<Server>,
    Extension(ingress): Extension<Ingress>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response> {
    if body != json!({}) {
        return Err(Error::invalid());
    }
    let origin = server.allowlist.check(&headers)?;
    if origin.is_none() {
        return Err(Error::forbidden());
    }
    let device = server
        .auth
        .authenticate(&headers, origin.as_deref(), ingress, auth::now_ms())?;
    if !auth::constant_time_eq_opt(auth::single(&headers, "x-harness-csrf")?, &server.auth.csrf(&device)) {
        return Err(Error::forbidden());
    }
    server.auth.revoke_session(&device.id, auth::now_ms())?;
    let secure = if origin.is_some_and(|o| o.starts_with("https://")) {
        "; Secure"
    } else {
        ""
    };
    let mut response = Json(json!({"ok":true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        format!("{}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}", auth::cookie_name(&headers)?)
            .parse()
            .map_err(|_| Error::internal())?,
    );
    Ok(response)
}
