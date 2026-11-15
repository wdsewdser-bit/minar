//! PKCE S256 与一次性 state 校验；不打开浏览器、不执行真实登录。
//! PKCE S256 and single-use state validation; never opens a browser or performs a real login.
use super::auth::AuthError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::Url;
use sha2::{Digest, Sha256};
use tokio::time::{Duration, Instant};
#[derive(Clone, Debug)]
pub struct OAuthConfig {
    pub authorization_url: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
}
impl OAuthConfig {
    pub fn validate(&self) -> Result<(), AuthError> {
        let auth = Url::parse(&self.authorization_url).map_err(|_| AuthError::InvalidConfig)?;
        let redirect = Url::parse(&self.redirect_uri).map_err(|_| AuthError::InvalidConfig)?;
        let loopback = matches!(redirect.host_str(), Some("127.0.0.1" | "[::1]"));
        if auth.scheme() != "https"
            || auth.host_str().is_none()
            || !auth.username().is_empty()
            || auth.password().is_some()
            || auth.query().is_some()
            || auth.fragment().is_some()
            || self.client_id.is_empty()
            || !redirect.username().is_empty()
            || redirect.password().is_some()
            || redirect.query().is_some()
            || redirect.fragment().is_some()
            || !(redirect.scheme() == "https" && redirect.host_str().is_some()
                || redirect.scheme() == "http" && loopback)
        {
            return Err(AuthError::InvalidConfig);
        }
        Ok(())
    }
}
/// verifier/code 故意不实现 Debug/Serialize。/ Deliberately no Debug/Serialize for verifier/code.
pub struct CodeExchange {
    pub code: String,
    pub verifier: String,
    pub client_id: String,
    pub redirect_uri: String,
}
pub struct AuthorizationAttempt {
    config: OAuthConfig,
    state: String,
    verifier: String,
    created: Instant,
}
impl AuthorizationAttempt {
    pub fn begin(config: OAuthConfig) -> Result<(Self, String), AuthError> {
        config.validate()?;
        let mut random = [0u8; 64];
        getrandom::getrandom(&mut random).map_err(|_| AuthError::EntropyUnavailable)?;
        let state = URL_SAFE_NO_PAD.encode(&random[..32]);
        let verifier = URL_SAFE_NO_PAD.encode(&random[32..]);
        let challenge = pkce_challenge(&verifier)?;
        let mut url =
            Url::parse(&config.authorization_url).map_err(|_| AuthError::InvalidConfig)?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &config.client_id)
            .append_pair("redirect_uri", &config.redirect_uri)
            .append_pair("scope", &config.scopes.join(" "))
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        Ok((
            Self {
                config,
                state,
                verifier,
                created: Instant::now(),
            },
            url.into(),
        ))
    }
    /// 消耗 attempt，任何失败都不能重放。/ Consumes the attempt, preventing replay even after failure.
    pub fn finish(self, callback: &str) -> Result<CodeExchange, AuthError> {
        if self.created.elapsed() >= Duration::from_secs(300) {
            return Err(AuthError::ExpiredAttempt);
        }
        let got = Url::parse(callback).map_err(|_| AuthError::InvalidCallback)?;
        let mut base = got.clone();
        base.set_query(None);
        if base.as_str() != self.config.redirect_uri || got.fragment().is_some() {
            return Err(AuthError::InvalidCallback);
        }
        let pairs: Vec<_> = got.query_pairs().collect();
        let states: Vec<_> = pairs.iter().filter(|(k, _)| k == "state").collect();
        if states.len() != 1 || !constant_eq(states[0].1.as_bytes(), self.state.as_bytes()) {
            return Err(AuthError::StateMismatch);
        }
        if pairs.iter().any(|(k, _)| k == "error") {
            return Err(AuthError::AuthorizationDenied);
        }
        let codes: Vec<_> = pairs.iter().filter(|(k, _)| k == "code").collect();
        if codes.len() != 1 || codes[0].1.is_empty() {
            return Err(AuthError::InvalidCallback);
        }
        Ok(CodeExchange {
            code: codes[0].1.to_string(),
            verifier: self.verifier,
            client_id: self.config.client_id,
            redirect_uri: self.config.redirect_uri,
        })
    }
}
pub fn pkce_challenge(verifier: &str) -> Result<String, AuthError> {
    if !(43..=128).contains(&verifier.len())
        || !verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    {
        return Err(AuthError::InvalidVerifier);
    }
    Ok(URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())))
}
fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (a, b)| diff | (a ^ b)) == 0
}
