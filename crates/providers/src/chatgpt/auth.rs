//! Account binding, writes to the key store and one refresh at a time. A permanent failure never switches the account.
//! Account binding, keyring commit and single-flight refresh; permanent failures never switch identity.
use super::{keyring::TokenKeyring, oauth::CodeExchange};
use crate::BoxFuture;
use harness_types::ProviderError;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    future::Future,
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
    #[error("HTTP 401 for superseded credentials; current authorization unchanged")]
    Superseded,
}
/// A passing problem must not become `AuthRequired`: that marks the account as signed out.
impl From<AuthError> for ProviderError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Temporary | AuthError::KeyringUnavailable => {
                Self::Transport { message: error.to_string(), retryable: error == AuthError::Temporary }
            }
            AuthError::Superseded => Self::AuthRequired { message: error.to_string() },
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
/// Temporary only for a failure that surely did not use up the rotating token; an unclear one is RefreshUncertain.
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
/// Credential version of a request. No Debug: it would print the tokens.
/// Credential version leased to a request; no Debug implementation to expose tokens.
struct AccessCredential {
    token: String,
    generation: u64,
    authorization_epoch: u64,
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
    async fn access_credential(&self, now_secs: u64) -> Result<AccessCredential, AuthError> {
        if !self.enabled {
            return Err(AuthError::Disabled);
        }
        // The lock is held across the refresh: whoever waits takes its result, and a rotated refresh token is stored first.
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
    /// Sends a request with the current token, and once more with a new one if the endpoint `refused` the token.
    /// The answer is the one to the last request, whatever it says.
    pub(super) async fn with_token<A, F: Future<Output = A>>(
        &self,
        send: impl Fn(String) -> F,
        refused: impl Fn(&A) -> bool,
    ) -> Result<A, AuthError> {
        let AccessCredential { token, generation, authorization_epoch } = self.access_credential(unix_now()).await?;
        let answer = send(token).await;
        if !refused(&answer) {
            return Ok(answer);
        }
        let renewed = self.refresh_rejected(generation, authorization_epoch, unix_now()).await?;
        Ok(send(renewed.token).await)
    }

    /// A token to replace one that was refused: the newer one another request already got, else a new one. A request
    /// from before a new sign-in is not repeated.
    async fn refresh_rejected(
        &self,
        generation: u64,
        authorization_epoch: u64,
        now_secs: u64,
    ) -> Result<AccessCredential, AuthError> {
        let state = self.state.clone().lock_owned().await;
        if state.authorization_epoch != authorization_epoch {
            return Err(AuthError::Superseded);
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
            return Ok(AccessCredential {
                token: tokens.access_token,
                generation: state.generation,
                authorization_epoch: state.authorization_epoch,
            });
        }
        self.refresh_locked(state, tokens, now_secs).await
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
