//! One local account, cancellable browser/device attempts, vault-only persistence.
#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
use super::{
    native::{self, NativeOAuth},
    quota::QuotaSnapshot,
    *,
};
use crate::{BoxFuture, ImageResolver, ModelStream, RequestProvider};
use harness_types::{PreparedRequest, ProviderError, RequestCapabilities, WireRequest};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{timeout, Duration},
};
use tokio_util::sync::CancellationToken;

fn quota_now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default().as_millis() as i64
}

pub struct ChatGptSession {
    current: Mutex<Option<Arc<AuthManager>>>,
    #[cfg(feature = "test-support")]
    test_account: Mutex<Option<String>>,
    loaded: AtomicBool,
    usage_refreshing: AtomicBool,
    usage_attempt: AtomicU64,
    epoch: Arc<AtomicU64>,
    #[cfg(test)]
    storage: Option<Arc<dyn TokenKeyring>>,
    operation: tokio::sync::Mutex<()>,
    pending: Mutex<Option<CancellationToken>>,
    login_state: Mutex<String>,
    models: Mutex<Vec<String>>,
    model_capabilities: Mutex<std::collections::BTreeMap<String, Value>>,
    pub quota: Arc<Mutex<QuotaSnapshot>>,
    oauth: Arc<NativeOAuth>,
}
impl Default for ChatGptSession {
    fn default() -> Self {
        Self {
            current: Mutex::new(None),
            #[cfg(feature = "test-support")]
            test_account: Mutex::new(None),
            loaded: AtomicBool::new(false),
            usage_refreshing: AtomicBool::new(false),
            usage_attempt: AtomicU64::new(0),
            epoch: Default::default(),
            #[cfg(test)]
            storage: None,
            operation: tokio::sync::Mutex::new(()),
            pending: Mutex::new(None),
            login_state: Mutex::new("idle".into()),
            models: Mutex::new(vec![]),
            model_capabilities: Default::default(),
            quota: Default::default(),
            oauth: Arc::new(NativeOAuth::default()),
        }
    }
}
impl ChatGptSession {
    fn keyring(&self) -> Result<Arc<dyn TokenKeyring>, AuthError> {
        #[cfg(test)]
        if let Some(storage) = &self.storage {
            return Ok(storage.clone());
        }
        Ok(Arc::new(OsTokenKeyring::new("current")?))
    }
    fn manager(&self, t: &TokenSet) -> Result<Arc<AuthManager>, AuthError> {
        Ok(Arc::new(AuthManager::new(
            true,
            native::ISSUER.into(),
            t.account_id.clone(),
            self.keyring()?,
            self.oauth.clone(),
        )?))
    }
    async fn load(&self) -> Result<(), AuthError> {
        if !self.loaded.load(Ordering::Acquire) {
            let tokens = self.keyring()?.load()?;
            if let Some(t) = tokens {
                if t.issuer != native::ISSUER {
                    return Err(AuthError::IdentityMismatch);
                }
                *self.current.lock().unwrap() = Some(self.manager(&t)?);
            }
            self.loaded.store(true, Ordering::Release);
        }
        Ok(())
    }
    pub fn request_usage(self: &Arc<Self>) {
        if self.current.lock().unwrap().is_none() {
            return;
        }
        let now = auth::unix_now();
        if now.saturating_sub(self.usage_attempt.load(Ordering::Acquire)) < 60
            || self.usage_refreshing.swap(true, Ordering::AcqRel)
        {
            return;
        }
        self.usage_attempt.store(now, Ordering::Release);
        let this = self.clone();
        tokio::spawn(async move {
            let _ = this.refresh_usage().await;
            this.usage_refreshing.store(false, Ordering::Release);
        });
    }
    pub async fn refresh_usage(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        let auth = self.auth()?;
        let token = auth.access_token(auth::unix_now()).await?;
        let sampled_at = quota_now_ms();
        let response = native::client()
            .get(native::USAGE_URL)
            .bearer_auth(token)
            .header("chatgpt-account-id", auth.account_id())
            .header("originator", "harness")
            .send()
            .await
            .map_err(|_| AuthError::Temporary)?;
        if !response.status().is_success() {
            return Err(if matches!(response.status().as_u16(), 401 | 403) {
                AuthError::LoginRequired
            } else {
                AuthError::Temporary
            });
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| AuthError::InvalidTokens)?;
        self.quota
            .lock()
            .unwrap()
            .observe_usage(&value, sampled_at);
        Ok(())
    }
    pub fn thinking_capabilities(&self) -> Value {
        json!(*self.model_capabilities.lock().unwrap())
    }
    pub fn models(&self) -> Vec<String> {
        self.models.lock().unwrap().clone()
    }
    fn auth(&self) -> Result<Arc<AuthManager>, AuthError> {
        self.current
            .lock()
            .unwrap()
            .clone()
            .ok_or(AuthError::LoginRequired)
    }
    /// Local account identity for scoping durable subscription work. Never sent to UI.
    pub fn current_account_id(&self) -> Option<String> {
        #[cfg(feature = "test-support")]
        if let Some(id) = self.test_account.lock().unwrap().clone() { return Some(id); }
        self.auth().ok().map(|auth| auth.account_id().to_owned())
    }

    /// Set an isolated account identity in offline cross-provider tests.
    #[cfg(feature = "test-support")]
    pub fn set_test_account(&self, id: &str) {
        *self.test_account.lock().unwrap() = Some(id.to_owned());
    }

    pub async fn status(&self) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        self.load().await?;
        Ok(
            json!({"logged_in":self.current.lock().unwrap().is_some(),"login_state":*self.login_state.lock().unwrap(),"models":self.models()}),
        )
    }
    pub async fn discover(&self) -> Result<Vec<String>, AuthError> {
        // Serialize with logout/account switches, but token refresh remains single-flight in AuthManager.
        let _op = self.operation.lock().await;
        self.load().await?;
        let auth = self.auth()?;
        let token = auth.access_token(auth::unix_now()).await?;
        let response = native::client()
            .get(format!("{}/models", native::BASE_URL))
            .query(&[("client_version", native::CATALOG_VERSION)])
            .bearer_auth(token)
            .header("chatgpt-account-id", auth.account_id())
            .header("originator", "harness")
            .send()
            .await
            .map_err(|_| AuthError::Temporary)?;
        if !response.status().is_success() {
            return Err(if matches!(response.status().as_u16(), 401 | 403) {
                AuthError::LoginRequired
            } else {
                AuthError::Temporary
            });
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| AuthError::InvalidTokens)?;
        let models = value["models"]
            .as_array()
            .ok_or(AuthError::InvalidTokens)?
            .iter()
            .filter(|m| m["visibility"].as_str() != Some("hide"))
            .filter_map(|m| m["slug"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if models.is_empty() {
            return Err(AuthError::InvalidTokens);
        }
        let metadata=value["models"].as_array().unwrap().iter().filter_map(|model| {
            let id=model["slug"].as_str()?;
            let levels=model["supported_reasoning_levels"].as_array().into_iter().flatten().filter_map(|v|v["effort"].as_str()).map(|s|if s=="none" {"off"}else{s}).collect::<Vec<_>>();
            let supports_vision = model["input_modalities"].as_array().map(|a| a.iter().any(|v| v.as_str() == Some("image")));
            let display_name = model["display_name"].as_str().or_else(|| model["title"].as_str());
            let context_window = model["context_window"].as_u64().or_else(|| model["max_context_tokens"].as_u64()).or_else(|| model["context_length"].as_u64());
            let max_output_tokens = model["max_output_tokens"].as_u64();
            let default_thinking = model["default_reasoning_level"].as_str().map(|s| if s == "none" { "off" } else { s });
            Some((id.to_owned(),json!({
                "supports_effort":!levels.is_empty(),
                "effort_levels":levels,
                "input_modalities":model["input_modalities"],
                "supports_vision": supports_vision,
                "display_name": display_name,
                "context_window": context_window,
                "max_output_tokens": max_output_tokens,
                "default_thinking": default_thinking
            })))
        }).collect();
        *self.model_capabilities.lock().unwrap() = metadata;
        *self.models.lock().unwrap() = models.clone();
        Ok(models)
    }
    fn cancel(&self) {
        if let Some(c) = self.pending.lock().unwrap().take() {
            c.cancel();
        }
    }
    async fn install_locked(&self, tokens: TokenSet) -> Result<(), AuthError> {
        if tokens.issuer != native::ISSUER {
            return Err(AuthError::IdentityMismatch);
        }
        let old = self.current.lock().unwrap().clone();
        if let Some(old) = old {
            old.invalidate().await;
        }
        self.keyring()?.store(&tokens)?;
        self.epoch.fetch_add(1, Ordering::AcqRel);
        *self.current.lock().unwrap() = Some(self.manager(&tokens)?);
        self.loaded.store(true, Ordering::Release);
        *self.quota.lock().unwrap() = QuotaSnapshot::default();
        self.models.lock().unwrap().clear();
        self.model_capabilities.lock().unwrap().clear();
        self.usage_attempt.store(0, Ordering::Release);
        Ok(())
    }
    pub async fn import_codex(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .ok_or(AuthError::InvalidConfig)?;
        let path = std::path::PathBuf::from(home).join(".codex/auth.json");
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|_| AuthError::LoginRequired)?;
        if metadata.len() > 1024 * 1024 {
            return Err(AuthError::InvalidTokens);
        }
        let text = tokio::fs::read_to_string(path)
            .await
            .map_err(|_| AuthError::LoginRequired)?;
        let tokens = native::parse_codex_auth(&text)?;
        self.cancel();
        self.install_locked(tokens).await?;
        *self.login_state.lock().unwrap() = "complete".into();
        Ok(())
    }
    pub async fn logout(&self) -> Result<(), AuthError> {
        let _op = self.operation.lock().await;
        self.cancel();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let old = self.current.lock().unwrap().take();
        if let Some(old) = old {
            old.invalidate().await;
        }
        self.loaded.store(true, Ordering::Release);
        self.models.lock().unwrap().clear();
        self.model_capabilities.lock().unwrap().clear();
        self.usage_attempt.store(0, Ordering::Release);
        *self.quota.lock().unwrap() = QuotaSnapshot::default();
        *self.login_state.lock().unwrap() = "idle".into();
        self.keyring()?.delete()
    }
    async fn finish_login(&self, cancel: &CancellationToken, result: Result<TokenSet, AuthError>) {
        let _op = self.operation.lock().await;
        if cancel.is_cancelled() {
            return;
        }
        let result = match result {
            Ok(tokens) => self.install_locked(tokens).await,
            Err(e) => Err(e),
        };
        *self.login_state.lock().unwrap() = match result {
            Ok(()) => "complete".into(),
            Err(e) => e.to_string(),
        };
        self.pending.lock().unwrap().take();
    }
    pub async fn browser_begin(self: &Arc<Self>) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1455)).await {
            Ok(l) => l,
            Err(_) => TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1457))
                .await
                .map_err(|_| AuthError::InvalidConfig)?,
        };
        let port = listener
            .local_addr()
            .map_err(|_| AuthError::InvalidConfig)?
            .port();
        let (attempt, url) = AuthorizationAttempt::begin(native::browser_config(port))?;
        let url = native::browser_url(&url)?;
        self.cancel();
        let cancel = CancellationToken::new();
        *self.pending.lock().unwrap() = Some(cancel.clone());
        *self.login_state.lock().unwrap() = "pending_browser".into();
        let this = self.clone();
        tokio::spawn(async move {
            let result = tokio::select! {_ = cancel.cancelled()=>return,r=timeout(Duration::from_secs(300),receive_callback(listener,port,attempt,this.oauth.clone()))=>r.unwrap_or(Err(AuthError::ExpiredAttempt))};
            this.finish_login(&cancel, result).await;
        });
        Ok(json!({"authorization_url":url,"expires_in":300,"method":"browser"}))
    }
    pub async fn device_begin(self: &Arc<Self>) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        let value = self.oauth.device_begin().await?;
        let id = value["device_auth_id"]
            .as_str()
            .ok_or(AuthError::InvalidTokens)?
            .to_owned();
        let code = value["user_code"]
            .as_str()
            .or_else(|| value["usercode"].as_str())
            .ok_or(AuthError::InvalidTokens)?
            .to_owned();
        let interval = value["interval"]
            .as_u64()
            .or_else(|| value["interval"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(5)
            .clamp(1, 900);
        self.cancel();
        let cancel = CancellationToken::new();
        *self.pending.lock().unwrap() = Some(cancel.clone());
        *self.login_state.lock().unwrap() = "pending_device".into();
        let this = self.clone();
        let prompt_code = code.clone();
        tokio::spawn(async move {
            let work = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(interval + 3)).await;
                    if let Some(tokens) = this.oauth.device_poll(&id, &code).await? {
                        break Ok(tokens);
                    }
                }
            };
            let result = tokio::select! {_ = cancel.cancelled()=>return,r=timeout(Duration::from_secs(900),work)=>r.unwrap_or(Err(AuthError::ExpiredAttempt))};
            this.finish_login(&cancel, result).await;
        });
        Ok(
            json!({"verification_url":format!("{}/codex/device",native::ISSUER),"user_code":prompt_code,"interval":interval,"expires_in":900,"method":"device"}),
        )
    }
    pub fn provider(
        self: &Arc<Self>,
        resolver: Option<Arc<dyn ImageResolver>>,
    ) -> Arc<dyn RequestProvider> {
        Arc::new(SessionProvider {
            session: self.clone(),
            resolver,
            prepared: Mutex::new(std::collections::VecDeque::new()),
        })
    }
    fn adapter(
        &self,
        resolver: Option<Arc<dyn ImageResolver>>,
    ) -> Result<ChatGptProvider, AuthError> {
        let quota = self.quota.clone();
        let epoch = self.epoch.clone();
        let expected_epoch = epoch.load(Ordering::Acquire);
        let transport = crate::ReqwestTransport::with_client(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build()
                .map_err(|_| AuthError::Temporary)?,
        )
        .with_header_observer(Arc::new(move |headers| {
            let mut quota = quota.lock().unwrap();
            if epoch.load(Ordering::Acquire) == expected_epoch {
                quota.observe(headers, quota_now_ms());
            }
        }));
        let mut provider = ChatGptProvider::with_transport(
            ChatGptConfig {
                enabled: true,
                responses_url: native::RESPONSES_URL.into(),
            },
            self.auth()?,
            Arc::new(transport),
        )?;
        if let Some(resolver) = resolver {
            provider = provider.with_image_resolver(resolver);
        }
        Ok(provider)
    }
}
struct SessionProvider {
    session: Arc<ChatGptSession>,
    resolver: Option<Arc<dyn ImageResolver>>,
    prepared: Mutex<std::collections::VecDeque<(String, Arc<ChatGptProvider>)>>,
}
impl RequestProvider for SessionProvider {
    fn capabilities(&self) -> RequestCapabilities {
        self.session
            .adapter(self.resolver.clone())
            .map(|p| p.capabilities())
            .unwrap_or_else(|_| {
                let mut c = crate::ResponsesProvider::new(crate::ResponsesConfig {
                    strip_historical_thinking: false,
                    ..Default::default()
                }).capabilities();
                c.reports_cache_write = false;
                c.rewind_available = false;
                c
            })
    }
    fn prepare(&self, mut r: PreparedRequest) -> Result<WireRequest, ProviderError> {
        let mut table = None;
        if let Some(capability) = self
            .session
            .model_capabilities
            .lock()
            .unwrap()
            .get(&r.model_id)
        {
            use crate::capabilities::{advertised_upper_effort, CapabilityTable, DynamicModelCapabilities};
            use harness_types::ThinkingLevel;
            if let Some(raw) = capability["effort_levels"].as_array() {
                let mut levels: Vec<ThinkingLevel> = raw.iter()
                    .filter_map(|level| serde_json::from_value(level.clone()).ok())
                    .collect();
                if levels.is_empty() && r.thinking == ThinkingLevel::Max {
                    levels.push(ThinkingLevel::Off);
                }
                if let Some(effort) = advertised_upper_effort(&levels, r.thinking) {
                    r.thinking = effort;
                } else if !raw.is_empty() && !levels.contains(&r.thinking) {
                    return Err(ProviderError::CapabilityUnsupported {
                        capability: "ChatGPT model does not advertise the requested reasoning effort".into(),
                    });
                }
                if !levels.is_empty() {
                    let mut capabilities = CapabilityTable::default();
                    let patch = DynamicModelCapabilities { supported_thinking_levels: Some(levels), ..Default::default() };
                    capabilities.register_or_fold_provider_models(
                        "chatgpt", "chatgpt", std::slice::from_ref(&r.model_id),
                        &[(r.model_id.clone(), patch)].into_iter().collect(), None,
                    );
                    table = Some(capabilities);
                }
            }
            if capability["input_modalities"]
                .as_array()
                .is_some_and(|m| !m.iter().any(|v| v == "image"))
                && r.messages
                    .iter()
                    .flat_map(|m| &m.blocks)
                    .any(|b| matches!(b, harness_types::Block::Image { .. }))
            {
                return Err(ProviderError::CapabilityUnsupported {
                    capability: "ChatGPT model does not advertise image input".into(),
                });
            }
        }
        let provider = Arc::new(
            self.session
                .adapter(self.resolver.clone())
                .map_err(provider_error)?,
        );
        let wire = match table.as_ref() {
            Some(table) => provider.prepare_with_capability_table(r, table)?,
            None => provider.prepare(r)?,
        };
        let key = format!("{}:{}", wire.request_key, wire.wire_hash);
        let mut prepared = self.prepared.lock().unwrap();
        if prepared.len() >= 128 {
            prepared.pop_front();
        }
        prepared.push_back((key, provider));
        Ok(wire)
    }
    fn start(
        &self,
        r: WireRequest,
        c: CancellationToken,
    ) -> BoxFuture<Result<ModelStream, ProviderError>> {
        let key = format!("{}:{}", r.request_key, r.wire_hash);
        let prepared = self.prepared.lock().unwrap();
        // A cache keeper replays this exact wire snapshot, using the original account manager.
        // Keep the bounded entry; logout still revokes that manager, never rebind to a new account.
        let provider = prepared.iter().find(|(k,_)| k==&key).map(|(_,p)|Arc::clone(p));
        Box::pin(async move {
            let provider = provider.ok_or_else(|| provider_error(AuthError::LoginRequired))?;
            provider.start(r, c).await
        })
    }
}
fn provider_error(e: AuthError) -> ProviderError {
    ProviderError::AuthRequired {
        message: format!("{e}; sign in again or explicitly select CPA / API key"),
    }
}
async fn receive_callback(
    listener: TcpListener,
    port: u16,
    attempt: AuthorizationAttempt,
    oauth: Arc<NativeOAuth>,
) -> Result<TokenSet, AuthError> {
    loop {
        let (mut socket, peer) = listener.accept().await.map_err(|_| AuthError::Temporary)?;
        if !peer.ip().is_loopback() {
            continue;
        }
        let mut bytes = Vec::new();
        let read = timeout(Duration::from_secs(5), async {
            loop {
                let mut chunk = [0; 1024];
                let n = socket.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..n]);
                if bytes.len() > 8192 || bytes.windows(4).any(|b| b == b"\r\n\r\n") {
                    break;
                }
            }
            Ok::<(), std::io::Error>(())
        })
        .await;
        if !matches!(read, Ok(Ok(()))) || bytes.len() > 8192 {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let path = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.split_whitespace().next());
        let Some(path) = path.filter(|p| p.starts_with("/auth/callback?")) else {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        };
        let result = match attempt.finish(&format!("http://127.0.0.1:{port}{path}")) {
            Ok(exchange) => oauth.exchange(exchange).await,
            Err(e) => Err(e),
        };
        let body = if result.is_ok() {
            "ChatGPT authorization received. Return to Harness to check sign-in status."
        } else {
            "ChatGPT sign-in failed. Return to Harness and start again."
        };
        let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
        let _ = socket.write_all(response.as_bytes()).await;
        return result;
    }
}
