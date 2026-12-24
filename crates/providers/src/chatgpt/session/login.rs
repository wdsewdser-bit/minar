//! Signing in through the browser or with a device code.

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration};
use tokio_util::sync::CancellationToken;

use super::super::auth::{AuthError, TokenSet};
use super::super::native::{self, NativeOAuth};
use super::super::oauth::AuthorizationAttempt;
use super::ChatGptSession;
use crate::chatgpt::auth::OAuthTransport;

impl ChatGptSession {
    pub(super) fn cancel(&self) {
        if let Some(c) = self.pending.lock().unwrap().take() {
            c.cancel();
        }
    }

    pub(super) async fn finish_login(
        &self,
        cancel: &CancellationToken,
        result: Result<TokenSet, AuthError>,
        add: bool,
    ) {
        let _op = self.operation.lock().await;
        if cancel.is_cancelled() {
            return;
        }
        let result = match result {
            Ok(tokens) => self.install(tokens, add).await,
            Err(e) => Err(e),
        };
        *self.login_state.lock().unwrap() = match result {
            Ok(()) => "complete".into(),
            Err(e) => e.to_string(),
        };
        self.pending.lock().unwrap().take();
    }

    pub async fn browser_begin(self: &Arc<Self>, add: bool) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1455)).await {
            Ok(l) => l,
            Err(_) => {
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 1457)).await.map_err(|_| AuthError::InvalidConfig)?
            }
        };
        let port = listener.local_addr().map_err(|_| AuthError::InvalidConfig)?.port();
        let (attempt, url) = AuthorizationAttempt::begin(native::browser_config(port))?;
        let url = native::browser_url(&url)?;
        self.cancel();
        let cancel = CancellationToken::new();
        *self.pending.lock().unwrap() = Some(cancel.clone());
        *self.login_state.lock().unwrap() = "pending_browser".into();
        let this = self.clone();
        tokio::spawn(async move {
            let result = tokio::select! {_ = cancel.cancelled()=>return,r=timeout(Duration::from_secs(300),receive_callback(listener,port,attempt,this.oauth.clone()))=>r.unwrap_or(Err(AuthError::ExpiredAttempt))};
            this.finish_login(&cancel, result, add).await;
        });
        Ok(json!({"authorization_url":url,"expires_in":300,"method":"browser"}))
    }

    pub async fn device_begin(self: &Arc<Self>, add: bool) -> Result<Value, AuthError> {
        let _op = self.operation.lock().await;
        let value = self.oauth.device_begin().await?;
        let id = value["device_auth_id"].as_str().ok_or(AuthError::InvalidTokens)?.to_owned();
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
            let work = this.oauth.device_approval(&id, &code, Duration::from_secs(interval + 3));
            let result = tokio::select! {_ = cancel.cancelled()=>return,r=timeout(Duration::from_secs(900),work)=>r.unwrap_or(Err(AuthError::ExpiredAttempt))};
            this.finish_login(&cancel, result, add).await;
        });
        Ok(
            json!({"verification_url":format!("{}/codex/device",native::ISSUER),"user_code":prompt_code,"interval":interval,"expires_in":900,"method":"device"}),
        )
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
        let path = text.lines().next().and_then(|l| l.strip_prefix("GET ")).and_then(|l| l.split_whitespace().next());
        let Some(path) = path.filter(|p| p.starts_with("/auth/callback?")) else {
            let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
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
