//! 账号绑定、密钥库提交与刷新单飞；永久失败绝不切换身份。
//! Account binding, keyring commit and single-flight refresh; permanent failures never switch identity.
use super::{
    keyring::TokenKeyring,
    oauth::{AuthorizationAttempt, CodeExchange},
};
use crate::BoxFuture;
use harness_types::ProviderError;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("ChatGPT experimental adapter is disabled")]
    Disabled,
    #[error("invalid explicit OAuth/ChatGPT configuration")]
    InvalidConfig,
    #[error("secure entropy unavailable")]
    EntropyUnavailable,
    #[error("invalid PKCE verifier")]
    InvalidVerifier,
    #[error("invalid OAuth callback")]
    InvalidCallback,
    #[error("OAuth state mismatch")]
    StateMismatch,
    #[error("OAuth attempt expired; explicitly restart login")]
    ExpiredAttempt,
    #[error("OAuth authorization denied")]
    AuthorizationDenied,
    #[error("the saved login cannot be read or written; the log of the server has the reason")]
    KeyringUnavailable,
    #[error("ChatGPT login required; no other account/provider fallback")]
    LoginRequired,
    #[error("OAuth identity mismatch; refusing account switch")]
    IdentityMismatch,
    #[error("此 ChatGPT 账号已添加。请使用无痕窗口或设备码登录另一个账号。")]
    DuplicateAccount,
    #[error("ChatGPT discovery superseded by an account change or a newer refresh")]
    DiscoverySuperseded,
    #[error("ChatGPT account not found")]
    AccountNotFound,
    #[error("OAuth permanently rejected credentials (invalid_grant/revoked); explicit login required")]
    Permanent,
    #[error("OAuth temporarily unavailable; retry later")]
    Temporary,
    #[error("OAuth refresh outcome uncertain; explicit login required")]
    RefreshUncertain,
    #[error("OAuth returned invalid or expired credentials")]
    InvalidTokens,
}
/// A passing problem must not become `AuthRequired`: that marks the account as signed out.
impl From<AuthError> for ProviderError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Temporary | AuthError::KeyringUnavailable => {
                Self::Transport { message: error.to_string(), retryable: error == AuthError::Temporary }
            }
            _ => Self::AuthRequired { message: format!("{error}; sign in again or explicitly select CPA / API key") },
        }
    }
}
/// Identity is routing metadata bound to issuer-delivered/imported credentials.
/// Decoding JWT claims is not signature verification; the upstream validates bearer tokens.
#[derive(Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub issuer: String,
    pub account_id: String,
    #[serde(default)]
    pub chatgpt_account_user_id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub plan_type: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub workspace_name: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_secs: u64,
}
impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenSet([REDACTED])")
    }
}
/// OAuth transport abstraction; native.rs implements the audited direct HTTPS flow.
/// Permanent OAuth failures map to Permanent; errors must never contain secrets.
/// 只有明确未消耗轮换令牌的故障才能报 Temporary，结果不明须报 RefreshUncertain。
/// Use Temporary only when rotation is known not to have occurred; otherwise return RefreshUncertain.
pub trait OAuthTransport: Send + Sync + 'static {
    fn exchange(&self, request: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>>;
    fn refresh(&self, previous: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>>;
}
#[derive(Default)]
struct State {
    cached: Option<TokenSet>,
    /// The vault did not take `cached` yet; what it holds is used up.
    unsaved: bool,
    terminal: Option<AuthError>,
    transient: Option<Instant>,
    generation: u64,
    authorization_epoch: u64,
}
/// 请求持有的凭据版本；不派生 Debug，避免泄漏令牌。
/// Credential version leased to a request; no Debug implementation to expose tokens.
pub(super) struct AccessCredential {
    pub token: String,
    pub generation: u64,
    pub authorization_epoch: u64,
}
#[derive(Clone)]
pub struct AuthManager {
    enabled: bool,
    issuer: String,
    account: String,
    keyring: Arc<dyn TokenKeyring>,
    transport: Arc<dyn OAuthTransport>,
    state: Arc<Mutex<State>>,
}
impl AuthManager {
    pub fn new(
        enabled: bool,
        issuer: String,
        account: String,
        keyring: Arc<dyn TokenKeyring>,
        transport: Arc<dyn OAuthTransport>,
    ) -> Result<Self, AuthError> {
        if issuer.is_empty() || account.is_empty() {
            return Err(AuthError::InvalidConfig);
        }
        Ok(Self { enabled, issuer, account, keyring, transport, state: Arc::new(Mutex::new(State::default())) })
    }
    /// 只在用户显式完成授权后安装凭据；不会隐式重新登录。
    /// Install credentials only after an explicit authorization; never silently re-login.
    pub async fn complete_authorization(&self, attempt: AuthorizationAttempt, callback: &str) -> Result<(), AuthError> {
        if !self.enabled {
            return Err(AuthError::Disabled);
        }
        let request = attempt.finish(callback)?;
        let mut state = self.state.clone().lock_owned().await;
        let tokens = tokio::time::timeout(Duration::from_secs(30), self.transport.exchange(request))
            .await
            .map_err(|_| AuthError::Temporary)??;
        self.validate(&tokens, unix_now())?;
        self.keyring_store(&tokens).await?;
        state.unsaved = false;
        // 显式授权划分独立纪元；普通 token 刷新只推进 generation。
        // Explicit authorization starts a new epoch; ordinary token refresh advances only generation.
        state.authorization_epoch += 1;
        state.generation += 1;
        state.cached = Some(tokens);
        state.terminal = None;
        state.transient = None;
        Ok(())
    }
    pub fn account_id(&self) -> &str {
        &self.account
    }
    pub async fn invalidate(&self) {
        let mut state = self.state.clone().lock_owned().await;
        state.authorization_epoch += 1;
        state.cached = None;
        state.unsaved = false;
        state.terminal = Some(AuthError::LoginRequired);
    }
    pub async fn access_token(&self, now_secs: u64) -> Result<String, AuthError> {
        self.access_credential(now_secs).await.map(|c| c.token)
    }
    pub(super) async fn access_credential(&self, now_secs: u64) -> Result<AccessCredential, AuthError> {
        if !self.enabled {
            return Err(AuthError::Disabled);
        }
        // 锁跨刷新持有：等待者复用同一结果，轮换 refresh token 先落密钥库。
        // Hold the lock across refresh: waiters share the result; persist rotated refresh tokens first.
        let mut state = self.state.clone().lock_owned().await;
        if let Some(e) = &state.terminal {
            return Err(e.clone());
        }
        if state.transient.is_some_and(|until| Instant::now() < until) {
            return Err(AuthError::Temporary);
        }
        let tokens = match &state.cached {
            Some(t) => t.clone(),
            None => self.keyring_load().await?.ok_or(AuthError::LoginRequired)?,
        };
        if state.unsaved {
            state.unsaved = self.keyring_store(&tokens).await.is_err();
        }
        self.validate_identity(&tokens)?;
        if !valid_secret(&tokens.access_token) || !valid_secret(&tokens.refresh_token) {
            return Err(AuthError::InvalidTokens);
        }
        if tokens.expires_at_secs > now_secs.saturating_add(30) {
            let token = tokens.access_token.clone();
            state.cached = Some(tokens);
            return Ok(AccessCredential {
                token,
                generation: state.generation,
                authorization_epoch: state.authorization_epoch,
            });
        }
        self.refresh_locked(state, tokens, now_secs).await
    }
    /// 同授权内复用已刷新的凭据；显式重新授权后不重放旧请求。
    /// Reuse refreshed credentials within the same authorization; never replay across explicit reauthorization.
    pub(super) async fn refresh_rejected(
        &self,
        generation: u64,
        authorization_epoch: u64,
        now_secs: u64,
    ) -> Result<Option<AccessCredential>, AuthError> {
        let state = self.state.clone().lock_owned().await;
        if state.authorization_epoch != authorization_epoch {
            return Ok(None);
        }
        if let Some(e) = &state.terminal {
            return Err(e.clone());
        }
        if state.transient.is_some_and(|until| Instant::now() < until) {
            return Err(AuthError::Temporary);
        }
        let tokens = state.cached.clone().ok_or(AuthError::LoginRequired)?;
        if state.generation != generation && tokens.expires_at_secs > now_secs.saturating_add(30) {
            self.validate(&tokens, now_secs)?;
            return Ok(Some(AccessCredential {
                token: tokens.access_token,
                generation: state.generation,
                authorization_epoch: state.authorization_epoch,
            }));
        }
        self.refresh_locked(state, tokens, now_secs).await.map(Some)
    }
    async fn refresh_locked(
        &self,
        mut state: tokio::sync::OwnedMutexGuard<State>,
        tokens: TokenSet,
        now_secs: u64,
    ) -> Result<AccessCredential, AuthError> {
        // A different process may already have rotated this credential.
        let disk = match state.unsaved {
            true => tokens.clone(),
            false => self.keyring_load().await?.ok_or(AuthError::LoginRequired)?,
        };
        self.validate_identity(&disk)?;
        if !valid_secret(&disk.refresh_token) || !valid_secret(&disk.access_token) {
            return Err(AuthError::InvalidTokens);
        }
        if disk.access_token != tokens.access_token && disk.expires_at_secs > now_secs.saturating_add(30) {
            state.generation += 1;
            state.cached = Some(disk.clone());
            return Ok(AccessCredential {
                token: disk.access_token,
                generation: state.generation,
                authorization_epoch: state.authorization_epoch,
            });
        }
        // The refresh owns the lock through persistence even if its waiter stops.
        let manager = self.clone();
        // The guard returns to this task so waiters wake only after the caller proceeds.
        let (state, result) = tokio::spawn(async move {
            let result = manager.commit_refresh(&mut state, disk, now_secs).await;
            (state, result)
        })
        .await
        .map_err(|_| AuthError::RefreshUncertain)?;
        drop(state);
        result
    }

    async fn commit_refresh(
        &self,
        state: &mut State,
        tokens: TokenSet,
        now_secs: u64,
    ) -> Result<AccessCredential, AuthError> {
        let refreshed = tokio::time::timeout(Duration::from_secs(30), self.transport.refresh(tokens)).await;
        let next = match refreshed {
            Ok(Ok(t)) => t,
            Ok(Err(AuthError::Temporary)) => {
                state.terminal = None;
                state.transient = Some(Instant::now() + Duration::from_secs(1));
                return Err(AuthError::Temporary);
            }
            Ok(Err(e)) => {
                state.terminal = Some(e.clone());
                return Err(e);
            }
            Err(_) => {
                state.terminal = Some(AuthError::RefreshUncertain);
                return Err(AuthError::RefreshUncertain);
            }
        };
        if let Err(e) = self.validate(&next, now_secs) {
            state.terminal = Some(e.clone());
            return Err(e);
        }
        // The old refresh token is used up. Without the vault the new one lives in memory until a later save works.
        state.unsaved = self.keyring_store(&next).await.is_err();
        let token = next.access_token.clone();
        state.generation += 1;
        state.cached = Some(next);
        state.terminal = None;
        state.transient = None;
        Ok(AccessCredential { token, generation: state.generation, authorization_epoch: state.authorization_epoch })
    }
    async fn keyring_load(&self) -> Result<Option<TokenSet>, AuthError> {
        let keyring = Arc::clone(&self.keyring);
        tokio::task::spawn_blocking(move || keyring.load()).await.map_err(|_| AuthError::KeyringUnavailable)?
    }
    async fn keyring_store(&self, tokens: &TokenSet) -> Result<(), AuthError> {
        let keyring = Arc::clone(&self.keyring);
        let tokens = tokens.clone();
        tokio::task::spawn_blocking(move || keyring.store(&tokens)).await.map_err(|_| AuthError::KeyringUnavailable)?
    }
    fn validate_identity(&self, tokens: &TokenSet) -> Result<(), AuthError> {
        if tokens.issuer != self.issuer || tokens.account_id != self.account {
            return Err(AuthError::IdentityMismatch);
        }
        Ok(())
    }
    fn validate(&self, tokens: &TokenSet, now: u64) -> Result<(), AuthError> {
        self.validate_identity(tokens)?;
        if !valid_secret(&tokens.access_token)
            || !valid_secret(&tokens.refresh_token)
            || tokens.expires_at_secs <= now.saturating_add(30)
        {
            return Err(AuthError::InvalidTokens);
        }
        Ok(())
    }
}
fn valid_secret(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_graphic())
}
pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
