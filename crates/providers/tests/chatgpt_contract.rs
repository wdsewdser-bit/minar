//! W08 OAuth/ChatGPT 离线契约；仅使用内存 keyring 和假传输。
//! W08 offline OAuth/ChatGPT contracts; memory keyring and fake transports only.
use harness_providers::{
    chatgpt::*,
    chatgpt::{auth::unix_now, oauth::pkce_challenge},
    BoxFuture, HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport,
    HttpTransportError, RequestProvider,
};
use harness_types::{PreparedRequest, ProviderError, WireRequest};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio_util::sync::CancellationToken;
#[derive(Default)]
struct MemoryKeyring {
    tokens: Mutex<Option<TokenSet>>,
    writes: AtomicUsize,
    fail: AtomicBool,
}
impl TokenKeyring for MemoryKeyring {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(AuthError::KeyringUnavailable);
        }
        Ok(self.tokens.lock().unwrap().clone())
    }
    fn store(&self, t: &TokenSet) -> Result<(), AuthError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(AuthError::KeyringUnavailable);
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        *self.tokens.lock().unwrap() = Some(t.clone());
        Ok(())
    }
}
struct OAuthFake {
    refreshes: AtomicUsize,
    exchanges: AtomicUsize,
    outcome: Mutex<Result<TokenSet, AuthError>>,
    delay: std::time::Duration,
    started: tokio::sync::Notify,
}
impl OAuthFake {
    fn new(outcome: Result<TokenSet, AuthError>) -> Self {
        Self {
            refreshes: AtomicUsize::new(0),
            exchanges: AtomicUsize::new(0),
            outcome: Mutex::new(outcome),
            delay: std::time::Duration::from_millis(10),
            started: tokio::sync::Notify::new(),
        }
    }
}
impl OAuthTransport for OAuthFake {
    fn exchange(&self, request: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>> {
        self.exchanges.fetch_add(1, Ordering::SeqCst);
        assert!(pkce_challenge(&request.verifier).is_ok());
        let r = self.outcome.lock().unwrap().clone();
        Box::pin(async move { r })
    }
    fn refresh(&self, previous: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>> {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        assert_eq!(previous.refresh_token, "refresh-old");
        let r = self.outcome.lock().unwrap().clone();
        let delay = self.delay;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            r
        })
    }
}
fn token(expires_at_secs: u64) -> TokenSet {
    TokenSet {
        issuer: "https://issuer.example".into(),
        account_id: "alice".into(),
        chatgpt_account_user_id: None,
        email: None,
        display_name: None,
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token: "access-old".into(),
        refresh_token: "refresh-old".into(),
        expires_at_secs,
    }
}
fn memory(tokens: Option<TokenSet>) -> Arc<MemoryKeyring> {
    Arc::new(MemoryKeyring {
        tokens: Mutex::new(tokens),
        ..Default::default()
    })
}
fn manager(enabled: bool, k: Arc<MemoryKeyring>, t: Arc<OAuthFake>) -> Arc<AuthManager> {
    Arc::new(
        AuthManager::new(
            enabled,
            "https://issuer.example".into(),
            "alice".into(),
            k,
            t,
        )
        .unwrap(),
    )
}
fn config() -> OAuthConfig {
    OAuthConfig {
        authorization_url: "https://issuer.example/authorize".into(),
        client_id: "registered-client".into(),
        redirect_uri: "http://127.0.0.1:8765/callback".into(),
        scopes: vec!["openid".into(), "offline_access".into()],
    }
}
fn callback(url: &str) -> String {
    let u = reqwest::Url::parse(url).unwrap();
    let state = u
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1
        .into_owned();
    format!("http://127.0.0.1:8765/callback?code=code-value&state={state}")
}
#[test]
fn pkce_matches_rfc7636_vector_and_rejects_bad_verifiers() {
    assert_eq!(
        pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").unwrap(),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert_eq!(
        pkce_challenge("short").unwrap_err(),
        AuthError::InvalidVerifier
    );
    assert!(pkce_challenge(&"!".repeat(43)).is_err());
    assert!(pkce_challenge(&"a".repeat(129)).is_err());
}
#[test]
fn authorization_uses_random_state_and_s256_and_keeps_verifier_private() {
    let (a, url) = AuthorizationAttempt::begin(config()).unwrap();
    let (_, url2) = AuthorizationAttempt::begin(config()).unwrap();
    assert_ne!(url, url2);
    let u = reqwest::Url::parse(&url).unwrap();
    let pairs: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(pairs["code_challenge_method"], "S256");
    assert_eq!(pairs["response_type"], "code");
    assert_eq!(pairs["state"].len(), 43);
    assert!(!pairs.contains_key("code_verifier"));
    let exchange = a.finish(&callback(&url)).unwrap();
    assert_eq!(
        pkce_challenge(&exchange.verifier).unwrap(),
        pairs["code_challenge"]
    );
}
#[test]
fn state_mismatch_missing_and_duplicates_are_rejected() {
    for suffix in [
        "code=x&state=wrong",
        "code=x",
        "code=x&state=wrong&state=also-wrong",
    ] {
        let (a, _) = AuthorizationAttempt::begin(config()).unwrap();
        assert!(matches!(
            a.finish(&format!("http://127.0.0.1:8765/callback?{suffix}")),
            Err(AuthError::StateMismatch)
        ));
    }
}
#[test]
fn duplicate_correct_state_cannot_bypass_validation() {
    let (a, url) = AuthorizationAttempt::begin(config()).unwrap();
    let c = callback(&url);
    let state = c.split("&state=").nth(1).unwrap();
    assert!(matches!(
        a.finish(&format!("{c}&state={state}")),
        Err(AuthError::StateMismatch)
    ));
}
#[test]
fn callback_uri_code_and_error_validations() {
    for change in [0, 1, 2, 3, 4] {
        let (a, url) = AuthorizationAttempt::begin(config()).unwrap();
        let c = callback(&url);
        let bad = match change {
            0 => c.replace(":8765", ":8766"),
            1 => format!("{c}#fragment"),
            2 => format!("{c}&code=second"),
            3 => c.replace("code=code-value", "code="),
            _ => format!("{c}&error=access_denied"),
        };
        assert!(a.finish(&bad).is_err());
    }
}
#[tokio::test(start_paused = true)]
async fn expired_attempt_is_rejected() {
    let (a, url) = AuthorizationAttempt::begin(config()).unwrap();
    tokio::time::advance(std::time::Duration::from_secs(301)).await;
    assert!(matches!(
        a.finish(&callback(&url)),
        Err(AuthError::ExpiredAttempt)
    ));
}
#[test]
fn insecure_or_ambiguous_registration_is_rejected() {
    for change in [0, 1, 2, 3, 4] {
        let mut c = config();
        match change {
            0 => c.authorization_url = "http://issuer.example/auth".into(),
            1 => c.redirect_uri = "http://remote.example/callback".into(),
            2 => c.client_id.clear(),
            3 => c.authorization_url.push_str("?state=injected"),
            _ => c.redirect_uri.push_str("?code=injected"),
        }
        assert!(AuthorizationAttempt::begin(c).is_err());
    }
}
#[tokio::test]
async fn disabled_auth_never_reads_keyring_or_refreshes() {
    let k = memory(None);
    k.fail.store(true, Ordering::SeqCst);
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    assert_eq!(
        manager(false, k, t.clone())
            .access_token(100)
            .await
            .unwrap_err(),
        AuthError::Disabled
    );
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn valid_keyring_token_is_reused_without_refresh() {
    let k = memory(Some(token(1000)));
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    assert_eq!(
        manager(true, k.clone(), t.clone())
            .access_token(100)
            .await
            .unwrap(),
        "access-old"
    );
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(k.writes.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn missing_credentials_do_not_fallback_to_other_identity() {
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    assert_eq!(
        manager(true, memory(None), t.clone())
            .access_token(100)
            .await
            .unwrap_err(),
        AuthError::LoginRequired
    );
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn refresh_is_single_flight_and_rotation_is_persisted() {
    let k = memory(Some(token(99)));
    let mut next = token(1000);
    next.access_token = "access-new".into();
    next.refresh_token = "refresh-new".into();
    let t = Arc::new(OAuthFake::new(Ok(next)));
    let a = manager(true, k.clone(), t.clone());
    let mut tasks = vec![];
    for _ in 0..24 {
        let a = a.clone();
        tasks.push(tokio::spawn(async move { a.access_token(100).await }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap().unwrap(), "access-new");
    }
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(k.writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        k.tokens.lock().unwrap().as_ref().unwrap().refresh_token,
        "refresh-new"
    );
}
#[tokio::test]
async fn permanent_refresh_failure_is_sticky_and_explicit() {
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    let a = manager(true, memory(Some(token(99))), t.clone());
    let mut tasks = vec![];
    for _ in 0..8 {
        let a = a.clone();
        tasks.push(tokio::spawn(async move { a.access_token(100).await }));
    }
    for task in tasks {
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(error, AuthError::Permanent);
        assert!(error.to_string().contains("explicit login"));
    }
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn concurrent_temporary_failure_is_coalesced() {
    let t = Arc::new(OAuthFake::new(Err(AuthError::Temporary)));
    let a = manager(true, memory(Some(token(99))), t.clone());
    let (x, y, z) = tokio::join!(
        a.access_token(100),
        a.access_token(100),
        a.access_token(100)
    );
    assert_eq!(x.unwrap_err(), AuthError::Temporary);
    assert_eq!(y.unwrap_err(), AuthError::Temporary);
    assert_eq!(z.unwrap_err(), AuthError::Temporary);
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn loaded_or_refreshed_identity_mismatch_is_never_installed() {
    for mismatch_on_refresh in [false, true] {
        let mut wrong = token(1000);
        wrong.account_id = "bob".into();
        let k = memory(Some(if mismatch_on_refresh {
            token(99)
        } else {
            wrong.clone()
        }));
        let t = Arc::new(OAuthFake::new(Ok(wrong)));
        let a = manager(true, k.clone(), t.clone());
        assert_eq!(
            a.access_token(100).await.unwrap_err(),
            AuthError::IdentityMismatch
        );
        assert_eq!(k.writes.load(Ordering::SeqCst), 0);
        assert_eq!(
            t.refreshes.load(Ordering::SeqCst),
            usize::from(mismatch_on_refresh)
        );
    }
}
#[tokio::test]
async fn keyring_failure_has_no_file_or_environment_fallback() {
    let k = memory(Some(token(1000)));
    k.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        manager(true, k, Arc::new(OAuthFake::new(Err(AuthError::Permanent))))
            .access_token(100)
            .await
            .unwrap_err(),
        AuthError::KeyringUnavailable
    );
}
#[tokio::test]
async fn rotated_credentials_are_not_returned_if_keyring_commit_fails() {
    let k = memory(Some(token(99)));
    let t = Arc::new(OAuthFake::new(Ok(token(1000))));
    let a = manager(true, k.clone(), t.clone());
    let first = {
        let a = a.clone();
        tokio::spawn(async move { a.access_token(100).await })
    };
    t.started.notified().await;
    k.fail.store(true, Ordering::SeqCst);
    assert_eq!(
        first.await.unwrap().unwrap_err(),
        AuthError::KeyringUnavailable
    );
    assert_eq!(
        a.access_token(100).await.unwrap_err(),
        AuthError::KeyringUnavailable
    );
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
}
#[tokio::test(start_paused = true)]
async fn refresh_timeout_is_uncertain_not_replayed() {
    let mut f = OAuthFake::new(Ok(token(1000)));
    f.delay = std::time::Duration::from_secs(90);
    let t = Arc::new(f);
    let a = manager(true, memory(Some(token(99))), t.clone());
    assert_eq!(
        a.access_token(100).await.unwrap_err(),
        AuthError::RefreshUncertain
    );
    assert_eq!(
        a.access_token(100).await.unwrap_err(),
        AuthError::RefreshUncertain
    );
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn explicit_authorization_validates_before_exchange_and_saves_only_to_keyring() {
    let k = memory(None);
    let t = Arc::new(OAuthFake::new(Ok(token(unix_now() + 3600))));
    let a = manager(true, k.clone(), t.clone());
    let (attempt, _) = AuthorizationAttempt::begin(config()).unwrap();
    assert!(a
        .complete_authorization(attempt, "http://127.0.0.1:8765/callback?code=x&state=wrong")
        .await
        .is_err());
    assert_eq!(t.exchanges.load(Ordering::SeqCst), 0);
    let (attempt, url) = AuthorizationAttempt::begin(config()).unwrap();
    a.complete_authorization(attempt, &callback(&url))
        .await
        .unwrap();
    assert_eq!(t.exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(k.writes.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn stopped_waiter_does_not_abandon_successful_refresh() {
    let t = Arc::new(OAuthFake::new(Ok(token(1000))));
    let k = memory(Some(token(99)));
    let a = manager(true, k.clone(), t.clone());
    let waiter = a.clone();
    let task = tokio::spawn(async move { waiter.access_token(100).await });
    t.started.notified().await;
    task.abort();
    let _ = task.await;
    assert!(a.access_token(100).await.is_ok());
    assert_eq!(k.writes.load(Ordering::SeqCst), 1);
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refresh_reloads_another_process_rotation() {
    let t = Arc::new(OAuthFake::new(Ok(token(1000))));
    let k = memory(Some(token(200)));
    let a = manager(true, k.clone(), t.clone());
    assert!(a.access_token(100).await.is_ok());
    let mut rotated = token(1000);
    rotated.access_token = "rotated".into();
    *k.tokens.lock().unwrap() = Some(rotated);
    assert_eq!(a.access_token(190).await.unwrap(), "rotated");
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelled_refresh_is_not_replayed_with_old_rotating_credentials() {
    let mut f = OAuthFake::new(Ok(token(1000)));
    f.delay = std::time::Duration::from_secs(90);
    let t = Arc::new(f);
    let a = manager(true, memory(Some(token(99))), t.clone());
    let task = {
        let a = a.clone();
        tokio::spawn(async move { a.access_token(100).await })
    };
    t.started.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(
        a.access_token(100).await.unwrap_err(),
        AuthError::RefreshUncertain
    );
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn invalid_refreshed_tokens_and_issuer_switch_are_rejected() {
    for mode in 0..3 {
        let mut next = token(1000);
        match mode {
            0 => next.issuer = "https://other.example".into(),
            1 => next.expires_at_secs = 100,
            _ => next.access_token = "injected\r\nheader".into(),
        }
        let k = memory(Some(token(99)));
        let t = Arc::new(OAuthFake::new(Ok(next)));
        let a = manager(true, k.clone(), t.clone());
        assert_eq!(
            a.access_token(100).await.unwrap_err(),
            if mode == 0 {
                AuthError::IdentityMismatch
            } else {
                AuthError::InvalidTokens
            }
        );
        assert_eq!(k.writes.load(Ordering::SeqCst), 0);
    }
}
#[tokio::test]
async fn disabled_pre_cancelled_adapter_request_does_not_refresh_or_send() {
    let h = http();
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    let a = manager(true, memory(Some(token(0))), t.clone());
    let p = ChatGptProvider::with_transport(ChatGptConfig::default(), a, h.clone()).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        p.start(wire(), cancel).await,
        Err(ProviderError::AuthRequired { .. })
    ));
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}
#[test]
fn secrets_are_redacted_from_debug() {
    let t = token(1000);
    let debug = format!("{t:?}");
    assert!(!debug.contains("access-old"));
    assert!(!debug.contains("refresh-old"));
    assert!(!debug.contains("alice"));
}
struct HttpFake {
    calls: AtomicUsize,
    seen: Mutex<Vec<HttpRequestSpec>>,
}
impl HttpTransport for HttpFake {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        _: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(req);
        Box::pin(async {
            Err(HttpTransportError::Status(HttpStatusFailure {
                status: 401,
                retry_after_ms: None,
                body: "private upstream error".into(),
            }))
        })
    }
}
fn http() -> Arc<HttpFake> {
    Arc::new(HttpFake {
        calls: AtomicUsize::new(0),
        seen: Mutex::new(vec![]),
    })
}
fn prepared() -> PreparedRequest {
    PreparedRequest {
        session_id: "s".into(),
        run_id: "r".into(),
        step_id: "p".into(),
        provider_id: "chatgpt".into(),
        model_id: "gpt-4.1".into(),
        tier: harness_types::Tier::Low,
        thinking: harness_types::ThinkingLevel::Off,
        quota_bucket_id: "chatgpt:experimental".into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: serde_json::json!([]),
        max_output_tokens: 100,
    }
}
fn wire() -> WireRequest {
    WireRequest {
        request_key: "r".into(),
        provider_id: "chatgpt".into(),
        model_id: "gpt-4.1".into(),
        wire_hash: "h".into(),
        payload: serde_json::json!({}),
    }
}
#[tokio::test]
async fn adapter_default_disabled_blocks_prepare_and_start_without_network() {
    let h = http();
    let a = manager(
        true,
        memory(Some(token(unix_now() + 3600))),
        Arc::new(OAuthFake::new(Err(AuthError::Permanent))),
    );
    let p = ChatGptProvider::with_transport(ChatGptConfig::default(), a, h.clone()).unwrap();
    assert!(matches!(
        p.prepare(prepared()),
        Err(ProviderError::AuthRequired { .. })
    ));
    assert!(matches!(
        p.start(wire(), CancellationToken::new()).await,
        Err(ProviderError::AuthRequired { .. })
    ));
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
    assert!(p.capabilities().supports_vision);
    assert!(!p.capabilities().can_strip_thinking_in_window);
    assert!(!p.capabilities().can_strip_thinking_mid_tool_loop);
    assert!(!p.capabilities().rewind_available);
    assert_eq!(p.capabilities().cache_ttl_secs, 3600);
}
#[cfg(not(feature = "chatgpt-experimental"))]
#[test]
fn enabling_adapter_requires_compile_time_opt_in() {
    let a = manager(
        true,
        memory(None),
        Arc::new(OAuthFake::new(Err(AuthError::Permanent))),
    );
    assert!(matches!(
        ChatGptProvider::with_transport(
            ChatGptConfig {
                enabled: true,
                responses_url: "https://approved.example/responses".into()
            },
            a,
            http()
        ),
        Err(AuthError::Disabled)
    ));
    assert!(matches!(
        OsTokenKeyring::new("test"),
        Err(AuthError::Disabled)
    ));
}
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn enabled_pre_cancelled_request_never_refreshes_or_sends() {
    let h = http();
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    let a = manager(true, memory(Some(token(0))), t.clone());
    let p = ChatGptProvider::with_transport(
        ChatGptConfig {
            enabled: true,
            responses_url: "https://approved.example/responses".into(),
        },
        a,
        h.clone(),
    )
    .unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        p.start(wire(), cancel).await,
        Err(ProviderError::Cancelled)
    ));
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn experimental_adapter_reuses_responses_and_401_is_permanent_without_identity_fallback() {
    let h = http();
    let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
    let a = manager(true, memory(Some(token(unix_now() + 3600))), t.clone());
    let p = ChatGptProvider::with_transport(
        ChatGptConfig {
            enabled: true,
            responses_url: "https://approved.example/responses".into(),
        },
        a,
        h.clone(),
    )
    .unwrap();
    let w = p.prepare(prepared()).unwrap();
    assert_eq!(w.payload["stream"], true);
    let mut other = prepared();
    other.provider_id = "openai".into();
    assert!(p.prepare(other).is_err());
    for _ in 0..2 {
        match p.start(w.clone(), CancellationToken::new()).await {
            Err(ProviderError::AuthRequired { message }) => {
                assert!(message.contains("permanently"));
                assert!(!message.contains("private"));
            }
            _ => panic!("expected explicit auth failure"),
        }
    }
    assert_eq!(h.calls.load(Ordering::SeqCst), 1);
    assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
    let seen = h.seen.lock().unwrap();
    assert_eq!(seen[0].url, "https://approved.example/responses");
    assert!(seen[0]
        .headers
        .contains(&("authorization".into(), "Bearer access-old".into())));
    assert!(!format!("{:?}", seen[0]).contains("access-old"));
}

/// 结构化 HTTP 状态与授权换代的离线回归测试。
/// Offline regressions for structured HTTP status and authorization generations.
#[cfg(feature = "chatgpt-experimental")]
mod status_and_generation {
    use super::*;
    use futures_core::Stream;
    use std::{
        collections::VecDeque,
        future::poll_fn,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::sync::Notify;

    enum Reply {
        Status(u16),
        Success,
        Delayed401(Arc<Notify>),
    }
    struct ScriptedHttp {
        replies: Mutex<VecDeque<Reply>>,
        seen: Mutex<Vec<HttpRequestSpec>>,
        started: Notify,
    }
    impl ScriptedHttp {
        fn new(replies: Vec<Reply>) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::new(vec![]),
                started: Notify::new(),
            })
        }
    }
    struct CompletedStream(bool);
    impl Stream for CompletedStream {
        type Item = Result<bytes::Bytes, ProviderError>;
        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if std::mem::replace(&mut self.0, false) {
                Poll::Ready(Some(Ok(bytes::Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n"))))
            } else {
                Poll::Ready(None)
            }
        }
    }
    impl HttpTransport for ScriptedHttp {
        fn post_sse(
            &self,
            req: HttpRequestSpec,
            _: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            self.seen.lock().unwrap().push(req);
            let reply = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected HTTP request");
            self.started.notify_one();
            Box::pin(async move {
                let status = match reply {
                    Reply::Success => {
                        return Ok(HttpSseResponse {
                            status: 200,
                            stream: Box::pin(CompletedStream(true)),
                        })
                    }
                    Reply::Status(code) => code,
                    Reply::Delayed401(release) => {
                        release.notified().await;
                        401
                    }
                };
                // body 故意误导，确保代码只依据结构化状态分支。
                // Deliberately misleading body ensures branching uses structured status only.
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status,
                    retry_after_ms: None,
                    body: "HTTP 401 invalid_grant private upstream text".into(),
                }))
            })
        }
    }
    fn provider(a: Arc<AuthManager>, h: Arc<ScriptedHttp>) -> Arc<ChatGptProvider> {
        Arc::new(
            ChatGptProvider::with_transport(
                ChatGptConfig {
                    enabled: true,
                    responses_url: "https://approved.example/responses".into(),
                },
                a,
                h,
            )
            .unwrap(),
        )
    }
    fn model_request(p: &ChatGptProvider, model: &str) -> WireRequest {
        let mut request = prepared();
        request.model_id = model.into();
        if model == "gpt-5-mini" {
            request.thinking = harness_types::ThinkingLevel::Low;
        }
        p.prepare(request).unwrap()
    }
    async fn assert_success(result: Result<harness_providers::ModelStream, ProviderError>) {
        let mut stream = match result {
            Ok(s) => s,
            Err(e) => panic!("request unexpectedly failed: {e}"),
        };
        let mut count = 0;
        while let Some(event) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            assert!(event.is_ok(), "unexpected stream failure: {event:?}");
            count += 1;
        }
        assert!(count > 0);
    }
    fn header(req: &HttpRequestSpec) -> &str {
        &req.headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .unwrap()
            .1
    }
    #[tokio::test]
    async fn model_a_403_does_not_prevent_model_b_with_same_credentials() {
        let h = ScriptedHttp::new(vec![Reply::Status(403), Reply::Success]);
        let t = Arc::new(OAuthFake::new(Err(AuthError::Permanent)));
        let a = manager(true, memory(Some(token(unix_now() + 3600))), t.clone());
        let p = provider(a.clone(), h.clone());
        match p
            .start(model_request(&p, "gpt-4.1"), CancellationToken::new())
            .await
        {
            Err(ProviderError::CapabilityUnsupported { capability }) => {
                assert!(capability.contains("HTTP 403"))
            }
            _ => panic!("expected model permission rejection"),
        }
        assert_success(
            p.start(model_request(&p, "gpt-5-mini"), CancellationToken::new())
                .await,
        )
        .await;
        assert_eq!(a.access_token(unix_now()).await.unwrap(), "access-old");
        assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
        let seen = h.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(header(&seen[0]), header(&seen[1]));
        assert_eq!(seen[1].body["model"], "gpt-5-mini");
    }
    #[tokio::test]
    async fn current_401_refreshes_and_retries_once_without_permanent_invalidation() {
        let h = ScriptedHttp::new(vec![Reply::Status(401), Reply::Success]);
        let mut next = token(unix_now() + 3600);
        next.access_token = "access-refreshed".into();
        let k = memory(Some(token(unix_now() + 3600)));
        let t = Arc::new(OAuthFake::new(Ok(next)));
        let a = manager(true, k.clone(), t.clone());
        let p = provider(a.clone(), h.clone());
        assert_success(
            p.start(model_request(&p, "gpt-4.1"), CancellationToken::new())
                .await,
        )
        .await;
        assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(k.writes.load(Ordering::SeqCst), 1);
        assert_eq!(
            a.access_token(unix_now()).await.unwrap(),
            "access-refreshed"
        );
        let seen = h.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(header(&seen[0]), "Bearer access-old");
        assert_eq!(header(&seen[1]), "Bearer access-refreshed");
    }
    #[tokio::test]
    async fn late_old_401_cannot_invalidate_explicit_reauthorization() {
        let release = Arc::new(Notify::new());
        let h = ScriptedHttp::new(vec![Reply::Delayed401(release.clone()), Reply::Success]);
        let mut next = token(unix_now() + 3600);
        next.access_token = "access-new-login".into();
        let t = Arc::new(OAuthFake::new(Ok(next)));
        let k = memory(Some(token(unix_now() + 3600)));
        let a = manager(true, k.clone(), t.clone());
        let p = provider(a.clone(), h.clone());
        let old = {
            let p = p.clone();
            tokio::spawn(async move {
                p.start(model_request(&p, "gpt-4.1"), CancellationToken::new())
                    .await
            })
        };
        h.started.notified().await;
        let (attempt, url) = AuthorizationAttempt::begin(config()).unwrap();
        a.complete_authorization(attempt, &callback(&url))
            .await
            .unwrap();
        *t.outcome.lock().unwrap() = Err(AuthError::Permanent);
        release.notify_one();
        assert!(
            matches!(old.await.unwrap(), Err(ProviderError::AuthRequired { message }) if message.contains("superseded"))
        );
        assert_success(
            p.start(model_request(&p, "gpt-5-mini"), CancellationToken::new())
                .await,
        )
        .await;
        assert_eq!(
            a.access_token(unix_now()).await.unwrap(),
            "access-new-login"
        );
        assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
        assert_eq!(t.exchanges.load(Ordering::SeqCst), 1);
        assert_eq!(k.writes.load(Ordering::SeqCst), 1);
        let seen = h.seen.lock().unwrap();
        assert_eq!(header(&seen[0]), "Bearer access-old");
        assert_eq!(header(&seen[1]), "Bearer access-new-login");
    }
    #[tokio::test]
    async fn concurrent_401_requests_reuse_new_refresh_generation_and_both_succeed() {
        let release = Arc::new(Notify::new());
        let h = ScriptedHttp::new(vec![
            Reply::Delayed401(release.clone()),
            Reply::Status(401),
            Reply::Success,
            Reply::Success,
        ]);
        let mut next = token(unix_now() + 3600);
        next.access_token = "access-refreshed".into();
        let t = Arc::new(OAuthFake::new(Ok(next)));
        let a = manager(true, memory(Some(token(unix_now() + 3600))), t.clone());
        let p = provider(a.clone(), h.clone());
        let old = {
            let p = p.clone();
            tokio::spawn(async move {
                p.start(model_request(&p, "gpt-4.1"), CancellationToken::new())
                    .await
            })
        };
        h.started.notified().await;
        assert_success(
            p.start(model_request(&p, "gpt-5-mini"), CancellationToken::new())
                .await,
        )
        .await;
        release.notify_one();
        assert_success(old.await.unwrap()).await;
        assert_eq!(
            a.access_token(unix_now()).await.unwrap(),
            "access-refreshed"
        );
        assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
        let seen = h.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(header(&seen[0]), "Bearer access-old");
        assert_eq!(header(&seen[1]), "Bearer access-old");
        assert_eq!(header(&seen[2]), "Bearer access-refreshed");
        assert_eq!(header(&seen[3]), "Bearer access-refreshed");
    }
    #[tokio::test]
    async fn explicit_reauthorization_with_same_token_still_does_not_replay_old_request() {
        let release = Arc::new(Notify::new());
        let h = ScriptedHttp::new(vec![Reply::Delayed401(release.clone()), Reply::Success]);
        // 即使授权结果的 token 相同，也不能跨用户显式授权重放请求。
        // Even an identical token must not allow replay across explicit user authorization.
        let tokens = token(unix_now() + 3600);
        let t = Arc::new(OAuthFake::new(Ok(tokens.clone())));
        let a = manager(true, memory(Some(tokens)), t.clone());
        let p = provider(a.clone(), h.clone());
        let old = {
            let p = p.clone();
            tokio::spawn(async move {
                p.start(model_request(&p, "gpt-4.1"), CancellationToken::new())
                    .await
            })
        };
        h.started.notified().await;
        let (attempt, url) = AuthorizationAttempt::begin(config()).unwrap();
        a.complete_authorization(attempt, &callback(&url))
            .await
            .unwrap();
        release.notify_one();
        assert!(
            matches!(old.await.unwrap(), Err(ProviderError::AuthRequired { message }) if message.contains("superseded"))
        );
        assert_eq!(h.seen.lock().unwrap().len(), 1);
        assert_eq!(t.refreshes.load(Ordering::SeqCst), 0);
        assert_eq!(t.exchanges.load(Ordering::SeqCst), 1);
        assert_success(
            p.start(model_request(&p, "gpt-5-mini"), CancellationToken::new())
                .await,
        )
        .await;
        assert_eq!(h.seen.lock().unwrap().len(), 2);
        assert_eq!(a.access_token(unix_now()).await.unwrap(), "access-old");
    }
    #[tokio::test]
    async fn waiting_401_reuses_single_flight_result_without_exceeding_one_retry() {
        let release = Arc::new(Notify::new());
        let h = ScriptedHttp::new(vec![
            Reply::Delayed401(release.clone()),
            Reply::Status(401),
            Reply::Success,
            Reply::Status(401),
        ]);
        let mut next = token(unix_now() + 3600);
        next.access_token = "access-refreshed".into();
        let t = Arc::new(OAuthFake::new(Ok(next)));
        let a = manager(true, memory(Some(token(unix_now() + 3600))), t.clone());
        let p = provider(a.clone(), h.clone());
        let old = {
            let p = p.clone();
            tokio::spawn(async move {
                p.start(model_request(&p, "gpt-4.1"), CancellationToken::new())
                    .await
            })
        };
        h.started.notified().await;
        let refreshing = {
            let p = p.clone();
            tokio::spawn(async move {
                p.start(model_request(&p, "gpt-5-mini"), CancellationToken::new())
                    .await
            })
        };
        // 在首个刷新持锁时释放旧 401，覆盖等待者复用结果的路径。
        // Release the old 401 while the first refresh holds the lock to exercise waiter reuse.
        t.started.notified().await;
        release.notify_one();
        assert_success(refreshing.await.unwrap()).await;
        assert!(
            matches!(old.await.unwrap(), Err(ProviderError::AuthRequired { message }) if message.contains("after refresh"))
        );
        assert_eq!(t.refreshes.load(Ordering::SeqCst), 1);
        let seen = h.seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(header(&seen[3]), "Bearer access-refreshed");
        assert_eq!(
            a.access_token(unix_now()).await.unwrap(),
            "access-refreshed"
        );
    }
}

#[cfg(feature = "chatgpt-experimental")]
#[test]
fn stable_developer_prefix_hint_does_not_change_oauth_wire() {
    use harness_types::backend::StableDeveloperPrefix;
    let h = http();
    let a = manager(
        true,
        memory(Some(token(unix_now() + 3600))),
        Arc::new(OAuthFake::new(Err(AuthError::Permanent))),
    );
    let p = ChatGptProvider::with_transport(
        ChatGptConfig { enabled: true, responses_url: "https://chatgpt.com/backend-api/codex/responses".into() },
        a, h.clone(),
    ).unwrap();
    let mut req = prepared();
    req.model_id = "gpt-6.3-astra".into();
    req.thinking = harness_types::ThinkingLevel::Max;
    req.system_layers = vec!["Standing rules".into()];
    let prefix = StableDeveloperPrefix::capture(&req.system_layers).unwrap();
    req.system_layers.push("Run-specific rules".into());
    let table = harness_providers::CapabilityTable::default();
    let legacy = p.prepare_with_capability_table(req.clone(), &table).unwrap();
    let hinted = p.prepare_with_stable_developer_prefix(req, &table, &prefix).unwrap();
    assert_eq!(hinted, legacy);
    assert_eq!(hinted.payload["instructions"], "Standing rules\n\nRun-specific rules");
    assert_eq!(hinted.payload["input"], serde_json::json!([]));
    assert_eq!(h.calls.load(Ordering::SeqCst), 0);
}
