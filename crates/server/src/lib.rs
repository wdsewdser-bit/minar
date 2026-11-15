//! W06：仅回环监听的认证 RPC 服务 / W06: authenticated RPC service bound exclusively to loopback.
pub mod agy_mcp;
pub mod auth;
pub mod replay;
pub mod rpc;
pub mod runtime_bridge;
use auth::{Allowlist, Auth, COOKIE_NAME};
use axum::{
    extract::{DefaultBodyLimit, Request, State},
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
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for Error {}
impl From<harness_store::StoreError> for Error {
    fn from(e: harness_store::StoreError) -> Self {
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

#[derive(Clone)]
pub struct Server {
    pub auth: Auth,
    pub dispatcher: Dispatcher,
    pub allowlist: Allowlist,
    pub rpc: Arc<rpc::RpcService>,
    pub runtime: Option<Arc<runtime_bridge::RuntimeService>>,
    pub web_dist: Option<PathBuf>,
}
impl Server {
    pub fn new(store: Store, allowlist: Allowlist) -> Result<Self> {
        let auth = Auth::new(store.clone());
        let dispatcher = Dispatcher::new(store)?;
        Ok(Self {
            rpc: Arc::new(rpc::RpcService::new()),
            auth,
            dispatcher,
            allowlist,
            runtime: None,
            web_dist: None,
        })
    }
    /// 挂载已装配的运行时服务 / Attach wired runtime service.
    pub fn with_runtime(mut self, runtime: Arc<runtime_bridge::RuntimeService>) -> Self {
        self.runtime = Some(runtime);
        self
    }
    /// 配置静态前端目录（web/dist）/ Configure static web/dist directory.
    pub fn with_web_dist(mut self, web_dist: PathBuf) -> Self {
        self.web_dist = Some(web_dist);
        self
    }
    pub fn router(self) -> Router {
        Router::new()
            .route(
                "/healthz",
                get(|| async { Json(json!({"ok":true,"protocol_major":1})) }),
            )
            .route("/", get(index))
            .route("/{*path}", get(static_asset))
            .route("/rpc", get(rpc::upgrade))
            .route("/auth/pair/consume", post(consume))
            .route("/auth/session", get(session))
            .route("/auth/logout", post(logout))
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .layer(middleware::from_fn_with_state(self.clone(), boundary))
            .with_state(self)
    }
    /// 监听器由本方法创建，调用者不能传入公网 socket / The listener is created here; public sockets cannot be supplied.
    pub async fn serve(
        self,
        port: u16,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        axum::serve(listener, self.router())
            .with_graceful_shutdown(shutdown)
            .await
    }
}
async fn boundary(State(server): State<Server>, request: Request, next: Next) -> Response {
    if let Err(e) = server.allowlist.check(request.headers()) {
        return e.into_response();
    }
    if request.uri().query().is_some() {
        return Error::invalid().into_response();
    }
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    response
}
const CSP_HEADER: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'";

async fn index(State(server): State<Server>) -> Response {
    if let Some(dist) = &server.web_dist {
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
    ([(header::CONTENT_TYPE,"text/html; charset=utf-8"),(header::CONTENT_SECURITY_POLICY,"default-src 'self'; script-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'")],"<!doctype html><html><title>Harness</title><body>Harness RPC v1</body></html>").into_response()
}

async fn static_asset(
    State(server): State<Server>,
    axum::extract::Path(path): axum::extract::Path<String>,
) -> Response {
    let Some(dist) = &server.web_dist else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(base) = std::fs::canonicalize(dist) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rel = Path::new(&path);
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let candidate = base.join(rel);
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !canonical.starts_with(&base) || !canonical.is_file() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(bytes) = tokio::fs::read(&canonical).await else {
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
    (
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_SECURITY_POLICY, CSP_HEADER),
        ],
        bytes,
    )
        .into_response()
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
    headers: HeaderMap,
    Json(input): Json<Consume>,
) -> Result<Response> {
    let origin = server.allowlist.check(&headers)?;
    let local = origin.as_deref().is_some_and(|o| {
        o.starts_with("http://127.0.0.1:")
            || o == "http://127.0.0.1"
            || o.starts_with("http://localhost:")
            || o == "http://localhost"
    });
    if input.client_kind == "web" && origin.is_none() {
        return Err(Error::forbidden());
    }
    if input.client_kind == "native" && origin.is_some() {
        return Err(Error::forbidden());
    }
    // 无 Origin 原生配对仍必须提供一次性码；主密钥不经 HTTP 返回 / Native pairing needs a one-shot code; the master key is never returned over HTTP.
    let (mut grant, token) = tokio::task::spawn_blocking(move || {
        server.auth.consume(
            &input.code_or_token,
            &input.label,
            &input.client_kind,
            local,
            auth::now_ms(),
        )
    })
    .await
    .map_err(|_| Error::internal())??;
    let mut response;
    if let Some(o) = origin {
        response = Json(grant).into_response();
        let secure = if o.starts_with("https://") {
            "; Secure"
        } else {
            ""
        };
        response.headers_mut().insert(
            header::SET_COOKIE,
            format!("{COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Strict{secure}")
                .parse()
                .map_err(|_| Error::internal())?,
        );
    } else {
        grant.token = Some(token);
        response = Json(grant).into_response();
    }
    Ok(response)
}
async fn session(State(server): State<Server>, headers: HeaderMap) -> Result<Json<Value>> {
    server.allowlist.check_session_get(&headers)?;
    let device = server.auth.cookie_session(&headers, auth::now_ms())?;
    Ok(Json(
        json!({"device_id":device.id,"scopes":device.scopes,"csrf_token":server.auth.csrf(&device)}),
    ))
}
async fn logout(
    State(server): State<Server>,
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
        .authenticate(&headers, origin.as_deref(), auth::now_ms())?;
    if auth::single(&headers, "x-harness-csrf")? != Some(server.auth.csrf(&device).as_str()) {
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
        format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{secure}")
            .parse()
            .map_err(|_| Error::internal())?,
    );
    Ok(response)
}
