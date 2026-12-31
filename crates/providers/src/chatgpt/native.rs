//! Direct Codex/OpenCode-compatible OAuth. Pinned endpoints, client id and catalog version follow.
use super::{auth::unix_now, AuthError, AuthManager, CodeExchange, OAuthConfig, OAuthTransport, TokenSet};
use crate::BoxFuture;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use std::time::Duration;
pub const ISSUER: &str = "https://auth.openai.com";
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const IMAGES_URL: &str = "https://chatgpt.com/backend-api/codex/images";
pub const SEARCH_URL: &str = "https://chatgpt.com/backend-api/codex/alpha/search";
pub const QUOTA_BUCKET: &str = "chatgpt:subscription";
/// Catalog compatibility version, not our User-Agent. Audited release rust-v0.177.1.
pub const CATALOG_VERSION: &str = "0.177.1";
pub const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

/// Reads a JSON document of the backend as the account of `auth`.
pub(super) async fn get_json(auth: &AuthManager, url: &str) -> Result<Value, AuthError> {
    let client = client();
    let send = |token: String| {
        let request = client.get(url).bearer_auth(token);
        request.header("chatgpt-account-id", auth.account_id()).header("originator", "harness").send()
    };
    let refused = |answer: &Result<reqwest::Response, _>| {
        answer.as_ref().is_ok_and(|response| response.status() == reqwest::StatusCode::UNAUTHORIZED)
    };
    let response = auth.with_token(send, refused).await?.map_err(|_| AuthError::Temporary)?;
    match response.status().as_u16() {
        200..=299 => response.json().await.map_err(|_| AuthError::Temporary),
        401 | 403 => Err(AuthError::LoginRequired),
        _ => Err(AuthError::Temporary),
    }
}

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
        Self { client: client(), issuer: issuer.trim_end_matches('/').into() }
    }
    async fn token(&self, form: Vec<(&str, String)>, previous: Option<TokenSet>) -> Result<TokenSet, AuthError> {
        let response =
            self.client.post(format!("{}/oauth/token", self.issuer)).form(&form).send().await.map_err(|e| {
                // Connect/builder failures never sent the refresh token, so rotation cannot have occurred.
                if previous.is_some() && !e.is_connect() && !e.is_builder() {
                    AuthError::RefreshUncertain
                } else {
                    AuthError::Temporary
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            // Deliberately never propagate the provider's raw body, URLs or credentials.
            return Err(match status.as_u16() {
                400 | 401 | 403 => AuthError::Permanent,
                // Turned away before the request was worked on: the refresh token is still good.
                429 | 503 => AuthError::Temporary,
                _ if previous.is_some() => AuthError::RefreshUncertain,
                _ => AuthError::Temporary,
            });
        }
        let value: Value = response.json().await.map_err(|_| AuthError::InvalidTokens)?;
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
            return Err(refused(response.status()));
        }
        response.json().await.map_err(|_| AuthError::InvalidTokens)
    }
    /// Asks until the user has confirmed the code. A passing network or server error costs one round, not the login.
    pub async fn device_approval(&self, id: &str, code: &str, interval: Duration) -> Result<TokenSet, AuthError> {
        loop {
            tokio::time::sleep(interval).await;
            match self.device_poll(id, code).await {
                Ok(Some(tokens)) => return Ok(tokens),
                Ok(None) | Err(AuthError::Temporary) => {}
                Err(error) => return Err(error),
            }
        }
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
            return Err(refused(response.status()));
        }
        let value: Value = response.json().await.map_err(|_| AuthError::InvalidTokens)?;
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
    // Pool metadata requests independently of long-running response streams.
    // Authorization remains per-request; the pool has no cookies or default credentials.
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")))
                .build()
                .expect("TLS client")
        })
        .clone()
}
pub fn browser_config(port: u16) -> OAuthConfig {
    OAuthConfig {
        authorization_url: format!("{ISSUER}/oauth/authorize"),
        client_id: CLIENT_ID.into(),
        redirect_uri: format!("http://127.0.0.1:{port}/auth/callback"),
        scopes: ["openid", "profile", "email", "offline_access"].into_iter().map(str::to_owned).collect(),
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
fn refused(status: reqwest::StatusCode) -> AuthError {
    if status.as_u16() == 429 || status.is_server_error() {
        AuthError::Temporary
    } else {
        AuthError::AuthorizationDenied
    }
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
    v["https://api.openai.com/auth"]["chatgpt_account_id"].as_str().or_else(|| v["chatgpt_account_id"].as_str())
}
fn user_id(v: &Value) -> Option<&str> {
    v["https://api.openai.com/auth"]["chatgpt_account_user_id"]
        .as_str()
        .or_else(|| v["chatgpt_account_user_id"].as_str())
        .filter(|s| !s.is_empty())
}

fn email(v: &Value) -> Option<&str> {
    v["email"].as_str().or_else(|| v["https://api.openai.com/profile"]["email"].as_str())
}

#[test]
fn extracts_workspace_metadata_from_auth_claims() {
    let claims = serde_json::json!({"https://api.openai.com/auth": {
        "chatgpt_account_id":"team-account", "chatgpt_account_user_id":"same-user",
        "chatgpt_plan_type":"team", "workspace_id":"org-team",
        "organizations":[{"id":"personal", "title":"Wrong"}, {"id":"org-team", "title":"Example Team"}]
    }});
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
    let tokens = tokens_from_response(
        &serde_json::json!({
            "access_token":format!("header.{payload}.signature"), "refresh_token":"synthetic", "expires_in":3600
        }),
        None,
        ISSUER,
    )
    .unwrap();
    assert_eq!(tokens.plan_type.as_deref(), Some("team"));
    assert_eq!(tokens.workspace_id.as_deref(), Some("org-team"));
    assert_eq!(tokens.workspace_name.as_deref(), Some("Example Team"));
}

fn workspace_metadata(tokens: &mut TokenSet, claims: &Value) {
    let auth = &claims["https://api.openai.com/auth"];
    if account(claims).is_some_and(|id| id != tokens.account_id) {
        return;
    }
    let organization =
        auth["organizations"].as_array().or_else(|| claims["organizations"].as_array()).and_then(|orgs| {
            orgs.iter().find(|org| {
                org["account_id"] == tokens.account_id
                    || org["id"] == tokens.account_id
                    || auth["workspace_id"].as_str().is_some_and(|id| org["id"] == id)
            })
        });
    if tokens.plan_type.is_none() {
        tokens.plan_type = auth["chatgpt_plan_type"]
            .as_str()
            .or_else(|| claims["chatgpt_plan_type"].as_str())
            .or_else(|| organization.and_then(|org| org["plan_type"].as_str()))
            .or_else(|| {
                (auth["is_team_workspace"] == true || organization.is_some_and(|org| org["is_team_workspace"] == true))
                    .then_some("team")
            })
            .map(str::to_ascii_lowercase);
    }
    if tokens.workspace_id.is_none() {
        tokens.workspace_id = auth["chatgpt_workspace_id"]
            .as_str()
            .or_else(|| auth["workspace_id"].as_str())
            .or_else(|| organization.and_then(|org| org["id"].as_str()))
            .map(str::to_owned);
    }
    if tokens.workspace_name.is_none() {
        tokens.workspace_name = auth["chatgpt_workspace_name"]
            .as_str()
            .or_else(|| auth["workspace_name"].as_str())
            .or_else(|| organization.and_then(|org| org["name"].as_str().or_else(|| org["title"].as_str())))
            .map(str::to_owned);
    }
}

pub(super) fn recover_identity(tokens: &mut TokenSet) {
    if let Some(v) = claims(&tokens.access_token) {
        tokens.chatgpt_account_user_id =
            tokens.chatgpt_account_user_id.take().or_else(|| user_id(&v).map(str::to_owned));
        tokens.email = tokens.email.take().or_else(|| email(&v).map(str::to_owned));
        workspace_metadata(tokens, &v);
    }
}

fn tokens_from_response(v: &Value, previous: Option<&TokenSet>, issuer: &str) -> Result<TokenSet, AuthError> {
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
    let chatgpt_account_user_id =
        id_claims.as_ref().and_then(user_id).or_else(|| access_claims.as_ref().and_then(user_id));
    let previous_id = previous.and_then(|p| p.chatgpt_account_user_id.as_deref());
    if matches!((previous_id, chatgpt_account_user_id), (Some(old), Some(new)) if old != new) {
        return Err(AuthError::IdentityMismatch);
    }
    let refresh_token = if v.get("refresh_token").is_some() {
        required(v, "refresh_token")?
    } else {
        previous.map(|p| p.refresh_token.clone()).ok_or(AuthError::InvalidTokens)?
    };
    let expires_at_secs = v["expires_in"]
        .as_u64()
        .map(|s| unix_now().saturating_add(s))
        .or_else(|| access_claims.as_ref().and_then(|v| v["exp"].as_u64()))
        .ok_or(AuthError::InvalidTokens)?;
    let mut tokens = TokenSet {
        issuer: issuer.into(),
        account_id,
        chatgpt_account_user_id: chatgpt_account_user_id.or(previous_id).map(str::to_owned),
        email: id_claims
            .as_ref()
            .and_then(email)
            .or_else(|| access_claims.as_ref().and_then(email))
            .map(str::to_owned)
            .or_else(|| previous.and_then(|p| p.email.clone())),
        display_name: id_claims
            .as_ref()
            .and_then(|v| v["name"].as_str())
            .map(str::to_owned)
            .or_else(|| previous.and_then(|p| p.display_name.clone())),
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token,
        refresh_token,
        expires_at_secs,
    };
    for claims in id_claims.iter().chain(access_claims.iter()) {
        workspace_metadata(&mut tokens, claims);
    }
    if let Some(previous) = previous {
        tokens.plan_type = tokens.plan_type.or_else(|| previous.plan_type.clone());
        tokens.workspace_id = tokens.workspace_id.or_else(|| previous.workspace_id.clone());
        tokens.workspace_name = tokens.workspace_name.or_else(|| previous.workspace_name.clone());
    }
    tokens.workspace_id.get_or_insert_with(|| tokens.account_id.clone());
    Ok(tokens)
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
        || id_claims.as_ref().and_then(account).is_some_and(|id| id != account_id)
    {
        return Err(AuthError::IdentityMismatch);
    }
    if let Some(provenance) = t.get("oauth_provenance") {
        if provenance["issuer"].as_str().is_some_and(|s| s != ISSUER)
            || provenance["client_id"].as_str().is_some_and(|s| s != CLIENT_ID)
        {
            return Err(AuthError::IdentityMismatch);
        }
    }
    let expires_at_secs = access_claims["exp"].as_u64().ok_or(AuthError::InvalidTokens)?;
    let mut tokens = TokenSet {
        issuer: ISSUER.into(),
        account_id,
        chatgpt_account_user_id: id_claims
            .as_ref()
            .and_then(user_id)
            .or_else(|| user_id(&access_claims))
            .map(str::to_owned),
        email: id_claims.as_ref().and_then(email).or_else(|| email(&access_claims)).map(str::to_owned),
        display_name: id_claims.as_ref().and_then(|v| v["name"].as_str()).map(str::to_owned),
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token,
        refresh_token,
        expires_at_secs,
    };
    for claims in id_claims.iter().chain(std::iter::once(&access_claims)) {
        workspace_metadata(&mut tokens, claims);
    }
    tokens.workspace_id.get_or_insert_with(|| tokens.account_id.clone());
    Ok(tokens)
}
