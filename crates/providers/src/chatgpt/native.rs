//! Direct Codex/OpenCode-compatible OAuth. See docs/chatgpt-login.md for pinned sources.
use super::{auth::unix_now, AuthError, CodeExchange, OAuthConfig, OAuthTransport, TokenSet};
use crate::BoxFuture;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::time::Duration;
pub const ISSUER: &str = "https://auth.openai.com";
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const QUOTA_BUCKET: &str = "chatgpt:subscription";
/// Catalog compatibility version, not our User-Agent. Audited release rust-v0.169.0.
pub const CATALOG_VERSION: &str = "0.169.0";
pub const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
#[derive(Clone)]
pub struct NativeOAuth {
    client: reqwest::Client,
    issuer: String,
}
impl Default for NativeOAuth {
    fn default() -> Self {
        Self::new(ISSUER)
    }
}
impl NativeOAuth {
    pub fn new(issuer: &str) -> Self {
        Self {
            client: client(),
            issuer: issuer.trim_end_matches('/').into(),
        }
    }
    async fn token(
        &self,
        form: Vec<(&str, String)>,
        previous: Option<TokenSet>,
    ) -> Result<TokenSet, AuthError> {
        let response = self
            .client
            .post(format!("{}/oauth/token", self.issuer))
            .form(&form)
            .send()
            .await
            .map_err(|_| {
                if previous.is_some() {
                    AuthError::RefreshUncertain
                } else {
                    AuthError::Temporary
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            // Deliberately never propagate the provider's raw body, URLs or credentials.
            return Err(
                if status.as_u16() == 400 || status.as_u16() == 401 || status.as_u16() == 403 {
                    AuthError::Permanent
                } else if previous.is_some() {
                    AuthError::RefreshUncertain
                } else {
                    AuthError::Temporary
                },
            );
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| AuthError::InvalidTokens)?;
        tokens_from_response(&value, previous.as_ref(), &self.issuer)
    }
    pub async fn device_begin(&self) -> Result<Value, AuthError> {
        let response = self
            .client
            .post(format!("{}/api/accounts/deviceauth/usercode", self.issuer))
            .json(&json!({"client_id":CLIENT_ID}))
            .send()
            .await
            .map_err(|_| AuthError::Temporary)?;
        if !response.status().is_success() {
            return Err(AuthError::AuthorizationDenied);
        }
        response.json().await.map_err(|_| AuthError::InvalidTokens)
    }
    pub async fn device_poll(&self, id: &str, code: &str) -> Result<Option<TokenSet>, AuthError> {
        let response = self
            .client
            .post(format!("{}/api/accounts/deviceauth/token", self.issuer))
            .json(&json!({"device_auth_id":id,"user_code":code}))
            .send()
            .await
            .map_err(|_| AuthError::Temporary)?;
        if matches!(response.status().as_u16(), 403 | 404) {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(AuthError::AuthorizationDenied);
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| AuthError::InvalidTokens)?;
        self.exchange(CodeExchange {
            code: required(&value, "authorization_code")?,
            verifier: required(&value, "code_verifier")?,
            client_id: CLIENT_ID.into(),
            redirect_uri: format!("{}/deviceauth/callback", self.issuer),
        })
        .await
        .map(Some)
    }
}
impl OAuthTransport for NativeOAuth {
    fn exchange(&self, request: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>> {
        let this = self.clone();
        Box::pin(async move {
            this.token(
                vec![
                    ("grant_type", "authorization_code".into()),
                    ("client_id", request.client_id),
                    ("code", request.code),
                    ("redirect_uri", request.redirect_uri),
                    ("code_verifier", request.verifier),
                ],
                None,
            )
            .await
        })
    }
    fn refresh(&self, previous: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>> {
        let this = self.clone();
        Box::pin(async move {
            this.token(
                vec![
                    ("grant_type", "refresh_token".into()),
                    ("client_id", CLIENT_ID.into()),
                    ("refresh_token", previous.refresh_token.clone()),
                ],
                Some(previous),
            )
            .await
        })
    }
}
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("TLS client")
}
pub fn browser_config(port: u16) -> OAuthConfig {
    OAuthConfig {
        authorization_url: format!("{ISSUER}/oauth/authorize"),
        client_id: CLIENT_ID.into(),
        redirect_uri: format!("http://127.0.0.1:{port}/auth/callback"),
        scopes: ["openid", "profile", "email", "offline_access"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    }
}
pub fn browser_url(url: &str) -> Result<String, AuthError> {
    let mut url = reqwest::Url::parse(url).map_err(|_| AuthError::InvalidConfig)?;
    url.query_pairs_mut()
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", "harness");
    Ok(url.into())
}
fn required(v: &Value, key: &str) -> Result<String, AuthError> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b.is_ascii_control()))
        .map(str::to_owned)
        .ok_or(AuthError::InvalidTokens)
}
pub fn claims(jwt: &str) -> Option<Value> {
    let part = jwt.split('.').nth(1)?;
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).ok()?).ok()
}
fn account(v: &Value) -> Option<&str> {
    v["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .or_else(|| v["chatgpt_account_id"].as_str())
}
fn tokens_from_response(
    v: &Value,
    previous: Option<&TokenSet>,
    issuer: &str,
) -> Result<TokenSet, AuthError> {
    let access_token = required(v, "access_token")?;
    let id_claims = v["id_token"].as_str().and_then(claims);
    let access_claims = claims(&access_token);
    let account_id = id_claims
        .as_ref()
        .and_then(account)
        .or_else(|| access_claims.as_ref().and_then(account))
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.account_id.clone()))
        .ok_or(AuthError::InvalidTokens)?;
    if previous.is_some_and(|p| p.account_id != account_id) {
        return Err(AuthError::IdentityMismatch);
    }
    let refresh_token = if v.get("refresh_token").is_some() {
        required(v, "refresh_token")?
    } else {
        previous
            .map(|p| p.refresh_token.clone())
            .ok_or(AuthError::InvalidTokens)?
    };
    let expires_at_secs = v["expires_in"]
        .as_u64()
        .map(|s| unix_now().saturating_add(s))
        .or_else(|| access_claims.as_ref().and_then(|v| v["exp"].as_u64()))
        .ok_or(AuthError::InvalidTokens)?;
    Ok(TokenSet {
        issuer: issuer.into(),
        account_id,
        access_token,
        refresh_token,
        expires_at_secs,
    })
}
/// Read-only import; never print the input or return parse diagnostics containing it.
pub fn parse_codex_auth(text: &str) -> Result<TokenSet, AuthError> {
    let v: Value = serde_json::from_str(text).map_err(|_| AuthError::InvalidTokens)?;
    let t = &v["tokens"];
    let access_token = required(t, "access_token")?;
    let refresh_token = required(t, "refresh_token")?;
    let access_claims = claims(&access_token).ok_or(AuthError::InvalidTokens)?;
    let id_claims = t["id_token"].as_str().and_then(claims);
    let account_id = t["account_id"]
        .as_str()
        .or_else(|| id_claims.as_ref().and_then(account))
        .or_else(|| account(&access_claims))
        .ok_or(AuthError::InvalidTokens)?
        .to_owned();
    if account_id.is_empty() || account_id.bytes().any(|b| b.is_ascii_control()) {
        return Err(AuthError::InvalidTokens);
    }
    if account(&access_claims).is_some_and(|id| id != account_id)
        || id_claims
            .as_ref()
            .and_then(account)
            .is_some_and(|id| id != account_id)
    {
        return Err(AuthError::IdentityMismatch);
    }
    if let Some(provenance) = t.get("oauth_provenance") {
        if provenance["issuer"].as_str().is_some_and(|s| s != ISSUER)
            || provenance["client_id"]
                .as_str()
                .is_some_and(|s| s != CLIENT_ID)
        {
            return Err(AuthError::IdentityMismatch);
        }
    }
    let expires_at_secs = access_claims["exp"]
        .as_u64()
        .ok_or(AuthError::InvalidTokens)?;
    Ok(TokenSet {
        issuer: ISSUER.into(),
        account_id,
        access_token,
        refresh_token,
        expires_at_secs,
    })
}
