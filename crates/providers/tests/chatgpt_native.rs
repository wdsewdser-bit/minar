//! Direct HTTP contracts. Only loopback mock endpoints and synthetic credentials.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use harness_providers::{
    chatgpt::{
        native::{self, NativeOAuth},
        quota::QuotaSnapshot,
        *,
    },
    *,
};
use harness_types::*;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
#[derive(Default)]
struct Memory(Mutex<Option<TokenSet>>);
impl TokenKeyring for Memory {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        Ok(self.0.lock().unwrap().clone())
    }
    fn store(&self, t: &TokenSet) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = Some(t.clone());
        Ok(())
    }
    fn delete(&self) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}
fn jwt(value: Value) -> String {
    format!("e30.{}.signature", URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value).unwrap()))
}
/// Instead of a status: the server closes the connection.
const NO_ANSWER: u16 = 0;
fn server(replies: Vec<(u16, String, String)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let mut requests = vec![];
        for (status, headers, body) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
            let mut bytes = vec![];
            let mut expected = None;
            loop {
                let mut buf = [0; 1024];
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
                if expected.is_none() {
                    if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .unwrap()
                            .trim()
                            .parse::<usize>()
                            .unwrap();
                        expected = Some(end + 4 + len);
                    }
                }
                if expected.is_some_and(|len| bytes.len() >= len) {
                    break;
                }
            }
            requests.push(String::from_utf8(bytes).unwrap());
            if status == NO_ANSWER {
                continue;
            }
            write!(
                socket,
                "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    (base, handle)
}
fn response(status: u16, value: Value) -> (u16, String, String) {
    (status, "Content-Type: application/json\r\n".into(), value.to_string())
}
#[tokio::test]
async fn native_code_exchange_and_refresh_are_form_encoded_and_rotation_is_retained() {
    let id = jwt(json!({"https://api.openai.com/auth":{"chatgpt_account_id":"alice"}}));
    let (base, requests) = server(vec![
        response(200, json!({"id_token":id,"access_token":"access-a","refresh_token":"refresh-a","expires_in":3600})),
        response(200, json!({"access_token":"access-b","refresh_token":"refresh-b","expires_in":3600})),
    ]);
    let oauth = NativeOAuth::new(&base);
    let first = oauth
        .exchange(CodeExchange {
            code: "code+with space".into(),
            verifier: "v".repeat(43),
            client_id: native::CLIENT_ID.into(),
            redirect_uri: "http://127.0.0.1:1455/auth/callback".into(),
        })
        .await
        .unwrap();
    let next = oauth.refresh(first).await.unwrap();
    assert_eq!(next.account_id, "alice");
    assert_eq!(next.refresh_token, "refresh-b");
    let req = requests.join().unwrap();
    assert!(req[0].starts_with("POST /oauth/token "));
    assert!(req[0].contains("grant_type=authorization_code"));
    assert!(req[0].contains("code=code%2Bwith+space"));
    assert!(req[0].contains("code_verifier="));
    assert!(req[0].contains(native::CLIENT_ID));
    assert!(req[1].contains("grant_type=refresh_token"));
    assert!(req[1].contains("refresh_token=refresh-a"));
    assert_eq!(format!("{next:?}"), "TokenSet([REDACTED])");
}
#[tokio::test]
async fn device_pending_then_code_exchange_uses_hosted_redirect() {
    let id = jwt(json!({"chatgpt_account_id":"alice"}));
    let (base, requests) = server(vec![
        response(200, json!({"device_auth_id":"device-secret","user_code":"USER-CODE","interval":"5"})),
        response(403, json!({"error":"pending"})),
        response(200, json!({"authorization_code":"device-code","code_verifier":"v".repeat(43)})),
        response(200, json!({"id_token":id,"access_token":"access-a","refresh_token":"refresh-a","expires_in":3600})),
    ]);
    let oauth = NativeOAuth::new(&base);
    let begin = oauth.device_begin().await.unwrap();
    assert_eq!(begin["interval"], "5");
    assert!(oauth.device_poll("device-secret", "USER-CODE").await.unwrap().is_none());
    assert_eq!(oauth.device_poll("device-secret", "USER-CODE").await.unwrap().unwrap().account_id, "alice");
    let req = requests.join().unwrap();
    assert!(req[0].starts_with("POST /api/accounts/deviceauth/usercode "));
    assert!(req[1].contains("device-secret"));
    assert!(req[3].contains("deviceauth%2Fcallback"));
    assert!(req[3].contains("grant_type=authorization_code"));
}
#[tokio::test]
async fn a_passing_network_or_server_error_does_not_end_a_device_login() {
    let id = jwt(json!({"chatgpt_account_id":"alice"}));
    let (base, requests) = server(vec![
        response(NO_ANSWER, json!({})),
        response(429, json!({})),
        response(403, json!({"error":"pending"})),
        response(502, json!({})),
        response(200, json!({"authorization_code":"device-code","code_verifier":"v".repeat(43)})),
        response(200, json!({"id_token":id,"access_token":"access-a","refresh_token":"refresh-a","expires_in":3600})),
    ]);
    let oauth = NativeOAuth::new(&base);
    let tokens = oauth.device_approval("device", "CODE", std::time::Duration::from_millis(1)).await.unwrap();
    assert_eq!(tokens.account_id, "alice");
    assert_eq!(requests.join().unwrap().len(), 6);

    let (base, _) = server(vec![response(400, json!({"error":"denied"}))]);
    let denied = NativeOAuth::new(&base).device_approval("device", "CODE", std::time::Duration::from_millis(1)).await;
    assert_eq!(denied.unwrap_err(), AuthError::AuthorizationDenied);
}
#[tokio::test]
async fn only_an_unclear_answer_to_a_refresh_costs_the_login() {
    let tokens = |base: &str| TokenSet {
        issuer: base.to_owned(),
        account_id: "alice".into(),
        chatgpt_account_user_id: None,
        email: None,
        display_name: None,
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token: "access-a".into(),
        refresh_token: "refresh-a".into(),
        expires_at_secs: 0,
    };
    for (status, expected) in
        [(429, AuthError::Temporary), (503, AuthError::Temporary), (500, AuthError::RefreshUncertain)]
    {
        let (base, _) = server(vec![response(status, json!({}))]);
        assert_eq!(NativeOAuth::new(&base).refresh(tokens(&base)).await.unwrap_err(), expected, "{status}");
    }
}
#[tokio::test]
async fn permanent_refresh_errors_are_sanitized_and_not_replayed() {
    let (base, requests) =
        server(vec![response(400, json!({"error":"invalid_grant","description":"PRIVATE refresh-secret"}))]);
    let oauth = NativeOAuth::new(&base);
    let error = oauth
        .refresh(TokenSet {
            issuer: base.clone(),
            account_id: "alice".into(),
            chatgpt_account_user_id: None,
            email: None,
            display_name: None,
            plan_type: None,
            workspace_id: None,
            workspace_name: None,
            access_token: "access-a".into(),
            refresh_token: "refresh-secret".into(),
            expires_at_secs: 0,
        })
        .await
        .unwrap_err();
    assert_eq!(error, AuthError::Permanent);
    assert!(!error.to_string().contains("PRIVATE"));
    assert_eq!(requests.join().unwrap().len(), 1);
}
#[tokio::test]
async fn refresh_connect_failure_is_temporary_and_does_not_lock_the_account() {
    // A closed loopback port: the refresh token never leaves the machine.
    let base = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let keyring = Arc::new(Memory::default());
    keyring
        .store(&TokenSet {
            issuer: base.clone(),
            account_id: "alice".into(),
            chatgpt_account_user_id: None,
            email: None,
            display_name: None,
            plan_type: None,
            workspace_id: None,
            workspace_name: None,
            access_token: "access-a".into(),
            refresh_token: "refresh-a".into(),
            expires_at_secs: 0,
        })
        .unwrap();
    let auth =
        AuthManager::new(true, base.clone(), "alice".into(), keyring, Arc::new(NativeOAuth::new(&base))).unwrap();
    assert_eq!(auth.access_token(1).await.unwrap_err(), AuthError::Temporary);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    // Retried rather than stuck on a terminal RefreshUncertain.
    assert_eq!(auth.access_token(1).await.unwrap_err(), AuthError::Temporary);
}
struct Rewrite {
    base: String,
    inner: ReqwestTransport,
    seen: Arc<Mutex<Vec<HttpRequestSpec>>>,
}
impl HttpTransport for Rewrite {
    fn post_sse(
        &self,
        mut r: HttpRequestSpec,
        c: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        self.seen.lock().unwrap().push(r.clone());
        r.url = format!("{}/responses", self.base);
        self.inner.post_sse(r, c)
    }
}
fn prepared() -> PreparedRequest {
    PreparedRequest {
        session_id: "s".into(),
        run_id: "r".into(),
        step_id: "step".into(),
        provider_id: "chatgpt".into(),
        model_id: "subscription-model".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::High,
        quota_bucket_id: "chatgpt:default".into(),
        system_layers: vec!["Be concise".into()],
        messages: vec![],
        tools_schema: json!([{"name":"lookup","description":"lookup","parameters":{"type":"object","properties":{}}}]),
        max_output_tokens: 16,
    }
}
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn http_401_refresh_replay_headers_payload_and_quota_are_end_to_end() {
    let sse="event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
    let(base,requests)=server(vec![response(401,json!({"private":"never propagate"})),response(200,json!({"access_token":"access-b","refresh_token":"refresh-b","expires_in":3600})),(200,"Content-Type: text/event-stream\r\nx-codex-primary-used-percent: 12.5\r\nx-codex-primary-window-minutes: 300\r\nx-codex-primary-reset-at: 1900000000\r\nx-codex-secondary-used-percent: 67\r\nx-codex-secondary-window-minutes: 10080\r\nx-codex-secondary-reset-at: 1900500000\r\n".into(),sse.into())]);
    let memory = Arc::new(Memory(Mutex::new(Some(TokenSet {
        issuer: base.clone(),
        account_id: "alice".into(),
        chatgpt_account_user_id: None,
        email: None,
        display_name: None,
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token: "access-a".into(),
        refresh_token: "refresh-a".into(),
        expires_at_secs: auth::unix_now() + 3600,
    }))));
    let auth = Arc::new(
        AuthManager::new(true, base.clone(), "alice".into(), memory.clone(), Arc::new(NativeOAuth::new(&base)))
            .unwrap(),
    );
    let quota = Arc::new(Mutex::new(QuotaSnapshot::default()));
    let cache = quota.clone();
    let seen = Arc::new(Mutex::new(vec![]));
    let transport = Rewrite {
        base,
        seen: seen.clone(),
        inner: ReqwestTransport::new().with_header_observer(Arc::new(move |h| cache.lock().unwrap().observe(h, 1234))),
    };
    let provider = ChatGptProvider::with_transport(
        ChatGptConfig { enabled: true, responses_url: "https://subscription.test/responses".into() },
        auth,
        Arc::new(transport),
    )
    .unwrap();
    let wire = provider.prepare(prepared()).unwrap();
    assert_eq!(wire.payload["store"], false);
    assert_eq!(wire.payload["stream"], true);
    assert_eq!(wire.payload["instructions"], "Be concise");
    assert_eq!(wire.payload["reasoning"]["effort"], "high");
    assert!(wire.payload.get("max_output_tokens").is_none());
    assert_eq!(wire.payload["tools"][0]["name"], "lookup");
    let mut stream = provider.start(wire, CancellationToken::new()).await.unwrap();
    let mut text = String::new();
    let mut finished = false;
    while let Some(e) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        match e.unwrap() {
            ModelEvent::TextDelta { text: t } => text.push_str(&t),
            ModelEvent::Finished { .. } => finished = true,
            _ => {}
        }
    }
    assert_eq!(text, "ok");
    assert!(finished);
    let req = requests.join().unwrap();
    assert_eq!(req.len(), 3);
    assert!(req[0].contains("Bearer access-a"));
    assert!(req[2].contains("Bearer access-b"));
    assert!(req[2].contains("chatgpt-account-id: alice"));
    assert!(req[2].contains("originator: harness"));
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(memory.load().unwrap().unwrap().refresh_token, "refresh-b");
    let quota = quota.lock().unwrap();
    assert_eq!(quota.windows[0].id, "5h");
    assert_eq!(quota.windows[0].used_percent, 12.5);
    assert_eq!(quota.windows[0].reset_at_ms, Some(1900000000000));
    assert_eq!(quota.windows[1].id, "weekly");
}
#[test]
fn stale_usage_does_not_replace_newer_stream_headers() {
    let mut q = QuotaSnapshot::default();
    let mut h = reqwest::header::HeaderMap::new();
    for (name, value) in [
        ("x-codex-primary-used-percent", "88"),
        ("x-codex-primary-window-minutes", "300"),
        ("x-codex-primary-reset-at", "100"),
    ] {
        h.insert(name, value.parse().unwrap());
    }
    q.observe(&h, 20);
    let usage = |reset| json!({"rate_limit":{"primary_window":{"used_percent":72,"limit_window_seconds":18000,"reset_at":reset}}});
    for at in [10, 20, 30] {
        q.observe_usage(&usage(100), at);
        assert_eq!(q.windows[0].used_percent, 88.0);
        assert_eq!(q.observed_at_ms, Some(20));
    }
    q.observe_usage(&usage(200), 40);
    assert_eq!(q.windows[0].used_percent, 72.0);
    assert_eq!(q.observed_at_ms, Some(40));
}

#[test]
fn quota_uses_actual_window_sizes_and_missing_fields_do_not_invent_zero() {
    let mut h = reqwest::header::HeaderMap::new();
    for (k, v) in [
        ("x-codex-primary-used-percent", "9.5"),
        ("x-codex-primary-window-minutes", "10080"),
        ("x-codex-primary-reset-at", "1900000000"),
        ("x-codex-secondary-used-percent", "NaN"),
        ("x-codex-secondary-window-minutes", "300"),
    ] {
        h.insert(reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
    }
    let mut q = QuotaSnapshot::default();
    q.observe(&h, 42);
    assert_eq!(q.windows.len(), 1);
    assert_eq!(q.windows[0].id, "weekly");
    assert_eq!(q.windows[0].used_percent, 9.5);
    q.observe(&Default::default(), 43);
    assert_eq!(q.observed_at_ms, Some(42));
}
#[test]
fn import_is_explicit_validated_and_does_not_accept_api_key_only_auth() {
    let access = jwt(json!({"exp":1900000000,"https://api.openai.com/auth":{"chatgpt_account_id":"alice"}}));
    let t = native::parse_codex_auth(
        &json!({"tokens":{"access_token":access,"refresh_token":"r","account_id":"alice"}}).to_string(),
    )
    .unwrap();
    assert_eq!(t.expires_at_secs, 1900000000);
    assert_eq!(t.account_id, "alice");
    assert!(native::parse_codex_auth(r#"{"OPENAI_API_KEY":"secret"}"#).is_err());
    assert!(native::parse_codex_auth("not json PRIVATE").is_err());
    let mut value = json!({"tokens":{"access_token":jwt(json!({"exp":1900000000,"chatgpt_account_id":"alice"})),"refresh_token":"r","oauth_provenance":{"issuer":"https://evil.test"}}});
    assert_eq!(native::parse_codex_auth(&value.to_string()).unwrap_err(), AuthError::IdentityMismatch);
    value["tokens"]["oauth_provenance"] = json!({"client_id":"wrong-client"});
    assert_eq!(native::parse_codex_auth(&value.to_string()).unwrap_err(), AuthError::IdentityMismatch);
}
/// A paid account: Plus has 5 hours and a week. The numbers have the shape of CLIProxyAPI's codex_quota_test.go, in the
/// second fields of /wham/usage. Some plans only have the weekly window, in the primary position.
/// Paid-plan shapes from CLIProxyAPI fixtures: 5h + weekly, and weekly-only in the primary slot.
#[test]
fn usage_json_paid_plan_five_hour_weekly_and_weekly_only() {
    let mut q = QuotaSnapshot::default();
    q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":3,"limit_window_seconds":18000,"reset_at":1787231961},"secondary_window":{"used_percent":63,"limit_window_seconds":604800,"reset_at":1787290791}}}),1);
    assert_eq!(q.windows.len(), 2);
    assert_eq!((q.windows[0].window_minutes, q.windows[0].used_percent), (300, 3.0));
    assert_eq!((q.windows[1].window_minutes, q.windows[1].used_percent), (10080, 63.0));
    let mut weekly = QuotaSnapshot::default();
    weekly.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":48,"limit_window_seconds":604800,"reset_at":1786677299}}}),1);
    assert_eq!(weekly.windows.len(), 1);
    assert_eq!((weekly.windows[0].window_minutes, weekly.windows[0].used_percent), (10080, 48.0));
}

/// Plus became Pro on the same login: only the weekly window is left, nothing of the old 5 hours or the old secondary.
/// Plus -> Pro without re-login: only the weekly window remains; no stale 5h or secondary.
#[test]
fn usage_json_plan_change_to_pro_drops_stale_five_hour_window() {
    let mut q = QuotaSnapshot::default();
    q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":3,"limit_window_seconds":18000,"reset_at":1787231961},"secondary_window":{"used_percent":63,"limit_window_seconds":604800,"reset_at":1787290791}}}),1);
    q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":12,"limit_window_seconds":604800,"reset_at":1787290791}}}),2);
    assert_eq!(q.windows.len(), 1);
    assert_eq!((q.windows[0].window_minutes, q.windows[0].used_percent), (10080, 12.0));
    assert!(q.windows.iter().all(|w| w.window_minutes != 300));
    // An empty response keeps the last good snapshot.
    q.observe_usage(&json!({}), 3);
    assert_eq!(q.windows.len(), 1);
}

#[test]
fn usage_json_preserves_monthly_arbitrary_and_model_specific_windows() {
    let mut q = QuotaSnapshot::default();
    q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":1,"limit_window_seconds":2592000,"reset_at":1900000000}},"additional_rate_limits":[{"metered_feature":"codex_luna","rate_limit":{"primary_window":{"used_percent":25,"limit_window_seconds":5400,"reset_at":1900001000},"secondary_window":{"used_percent":75,"limit_window_seconds":604800,"reset_at":1900002000}}}]}),99);
    assert_eq!(q.windows.len(), 3);
    assert_eq!(q.windows[0].window_minutes, 43200);
    assert_eq!(q.windows[0].used_percent, 1.0);
    assert_eq!(q.windows[0].source, "chatgpt:/wham/usage");
    assert_eq!(q.windows[1].window_minutes, 90);
    assert_eq!(q.windows[1].limit_id, "codex-luna");
    assert_eq!(q.windows[2].window_minutes, 10080);
    q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":-1,"limit_window_seconds":18000}}}), 100);
    assert_eq!(q.observed_at_ms, Some(99));
}
#[test]
fn equal_duration_windows_remain_distinct_and_invalid_reset_stays_unknown() {
    let mut q = QuotaSnapshot::default();
    q.observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":10,"limit_window_seconds":3600,"reset_at":-1},"secondary_window":{"used_percent":20,"limit_window_seconds":3600,"reset_at":1900000000}}}),42);
    assert_eq!(q.windows.len(), 2);
    assert_eq!(q.windows[0].reset_at_ms, None);
    assert_ne!(q.windows[0].window_kind, q.windows[1].window_kind);
}
#[cfg(feature = "chatgpt-experimental")]
#[test]
fn subscription_images_reuse_a1_resolver_and_missing_bytes_fail_closed() {
    struct Image;
    impl ImageResolver for Image {
        fn resolve(&self, _: &BlobRef) -> Result<Vec<u8>, ProviderError> {
            Ok(vec![1, 2, 3])
        }
    }
    let auth = Arc::new(
        AuthManager::new(
            true,
            native::ISSUER.into(),
            "alice".into(),
            Arc::new(Memory::default()),
            Arc::new(NativeOAuth::default()),
        )
        .unwrap(),
    );
    let p = ChatGptProvider::with_transport(
        ChatGptConfig { enabled: true, responses_url: native::RESPONSES_URL.into() },
        auth,
        Arc::new(ReqwestTransport::new()),
    )
    .unwrap();
    let mut r = prepared();
    r.messages = vec![Message {
        id: "image".into(),
        seq: 1,
        role: Role::User,
        blocks: vec![Block::Image { blob: BlobRef::from_bytes(&[1, 2, 3], "image/png"), alt_text: None }],
        extracted_notes: vec![],
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete: true,
        native_items: vec![],
    }];
    assert!(matches!(p.prepare(r.clone()), Err(ProviderError::CapabilityUnsupported { .. })));
    let wire = p.with_image_resolver(Arc::new(Image)).prepare(r).unwrap();
    assert!(wire.payload.to_string().contains("data:image/png;base64,AQID"));
}
