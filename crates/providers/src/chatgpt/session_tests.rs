use super::*;
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn keepalive_replays_original_account_wire_after_real_request() {
    use crate::{
        ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError,
    };
    use harness_types::*;
    struct BytesOnce(Option<bytes::Bytes>);
    impl futures_core::Stream for BytesOnce {
        type Item = Result<bytes::Bytes, ProviderError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.0.take().map(Ok))
        }
    }
    struct Http(Mutex<Vec<serde_json::Value>>);
    impl HttpTransport for Http {
        fn post_sse(
            &self,
            request: HttpRequestSpec,
            _: CancellationToken,
        ) -> crate::BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            self.0.lock().unwrap().push(request.body);
            Box::pin(async {
                Ok(HttpSseResponse{stream:Box::pin(BytesOnce(Some(bytes::Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":8000,\"output_tokens\":1,\"input_tokens_details\":{\"cached_tokens\":7900}}}}\n\n")))) as ByteChunkStream,status:200})
            })
        }
    }
    let session = Arc::new(ChatGptSession {
        storage: Some(Arc::new(Memory::default())),
        ..Default::default()
    });
    session.install_locked(tokens("alice")).await.unwrap();
    let http = Arc::new(Http(Mutex::new(vec![])));
    let adapter = Arc::new(
        ChatGptProvider::with_transport(
            ChatGptConfig {
                enabled: true,
                responses_url: native::RESPONSES_URL.into(),
            },
            session.auth().unwrap(),
            http.clone(),
        )
        .unwrap(),
    );
    let wire = adapter
        .prepare(PreparedRequest {
            session_id: "s".into(),
            run_id: "r".into(),
            step_id: "p".into(),
            provider_id: "chatgpt".into(),
            model_id: "synthetic-model".into(),
            tier: Tier::Low,
            thinking: ThinkingLevel::Low,
            quota_bucket_id: native::QUOTA_BUCKET.into(),
            system_layers: vec!["same system".into()],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 100,
        })
        .unwrap();
    let key = format!("{}:{}", wire.request_key, wire.wire_hash);
    let p = SessionProvider {
        session: session.clone(),
        resolver: None,
        prepared: Mutex::new(std::collections::VecDeque::from([(key, adapter)])),
    };
    for n in 0..2 {
        let mut request = wire.clone();
        if n == 1 {
            request.payload["max_output_tokens"] = json!(1);
            request.payload["store"] = json!(false);
        }
        let mut stream = p.start(request, CancellationToken::new()).await.unwrap();
        while let Some(event) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            event.unwrap();
        }
    }
    let sent = http.0.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1]["max_output_tokens"], 1);
    assert_eq!(sent[1]["store"], false);
    let mut expected = sent[0].clone();
    expected["max_output_tokens"] = json!(1);
    assert_eq!(sent[1], expected);
    drop(sent);
    session.logout().await.unwrap();
    session.install_locked(tokens("bob")).await.unwrap();
    assert!(matches!(
        p.start(wire, CancellationToken::new()).await,
        Err(ProviderError::AuthRequired { .. })
    ));
}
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
fn tokens(account: &str) -> TokenSet {
    TokenSet {
        issuer: native::ISSUER.into(),
        account_id: account.into(),
        access_token: "synthetic-access".into(),
        refresh_token: "synthetic-refresh".into(),
        expires_at_secs: auth::unix_now() + 3600,
    }
}
#[tokio::test]
async fn logout_deletes_vault_cancels_pending_and_never_resurrects_old_account() {
    let vault = Arc::new(Memory::default());
    let s = ChatGptSession {
        storage: Some(vault.clone()),
        ..Default::default()
    };
    s.install_locked(tokens("alice")).await.unwrap();
    let old = s.auth().unwrap();
    let cancel = CancellationToken::new();
    *s.pending.lock().unwrap() = Some(cancel.clone());
    s.models.lock().unwrap().push("synthetic-model".into());
    s.logout().await.unwrap();
    assert!(cancel.is_cancelled());
    assert!(vault.load().unwrap().is_none());
    assert_eq!(s.status().await.unwrap()["logged_in"], false);
    assert!(s.models().is_empty());
    assert_eq!(
        old.access_token(auth::unix_now()).await.unwrap_err(),
        AuthError::LoginRequired
    );
    s.finish_login(&cancel, Ok(tokens("bob"))).await;
    assert!(vault.load().unwrap().is_none());
}
#[tokio::test]
async fn restart_loads_vault_and_explicit_account_change_invalidates_old_manager() {
    let vault = Arc::new(Memory(Mutex::new(Some(tokens("alice")))));
    let s = ChatGptSession {
        storage: Some(vault.clone()),
        ..Default::default()
    };
    assert_eq!(s.status().await.unwrap()["logged_in"], true);
    let old = s.auth().unwrap();
    s.install_locked(tokens("bob")).await.unwrap();
    assert_eq!(s.auth().unwrap().account_id(), "bob");
    assert_eq!(
        old.access_token(auth::unix_now()).await.unwrap_err(),
        AuthError::LoginRequired
    );
    assert_eq!(vault.load().unwrap().unwrap().account_id, "bob");
}
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn prepared_request_cannot_be_sent_as_a_new_account_after_logout() {
    use harness_types::*;
    let s = Arc::new(ChatGptSession {
        storage: Some(Arc::new(Memory::default())),
        ..Default::default()
    });
    s.install_locked(tokens("alice")).await.unwrap();
    let p = s.provider(None);
    let wire = p
        .prepare(PreparedRequest {
            session_id: "s".into(),
            run_id: "r".into(),
            step_id: "p".into(),
            provider_id: "chatgpt".into(),
            model_id: "synthetic-model".into(),
            tier: Tier::Low,
            thinking: ThinkingLevel::Low,
            quota_bucket_id: native::QUOTA_BUCKET.into(),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 16,
        })
        .unwrap();
    s.logout().await.unwrap();
    s.install_locked(tokens("bob")).await.unwrap();
    assert!(matches!(
        p.start(wire, CancellationToken::new()).await,
        Err(ProviderError::AuthRequired { .. })
    ));
}
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn model_catalog_rejects_unadvertised_effort_before_network() {
    use harness_types::*;
    let s = Arc::new(ChatGptSession {
        storage: Some(Arc::new(Memory::default())),
        ..Default::default()
    });
    s.install_locked(tokens("alice")).await.unwrap();
    s.model_capabilities.lock().unwrap().insert(
        "synthetic".into(),
        json!({"effort_levels":["low","medium"],"input_modalities":["text"]}),
    );
    let p = s.provider(None);
    let mut request = PreparedRequest {
        session_id: "s".into(),
        run_id: "r".into(),
        step_id: "p".into(),
        provider_id: "chatgpt".into(),
        model_id: "synthetic".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Off,
        quota_bucket_id: native::QUOTA_BUCKET.into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 16,
    };
    assert!(matches!(
        p.prepare(request.clone()),
        Err(ProviderError::CapabilityUnsupported { .. })
    ));
    request.thinking = ThinkingLevel::Low;
    assert!(p.prepare(request.clone()).is_ok());
    for (levels, selected, expected) in [
        (json!(["low", "xhigh"]), ThinkingLevel::Max, "xhigh"),
        (json!(["low", "medium"]), ThinkingLevel::Max, "medium"),
        (json!(["low", "xhigh", "max"]), ThinkingLevel::Max, "max"),
        (json!(["low", "max"]), ThinkingLevel::XHigh, "max"),
    ] {
        s.model_capabilities.lock().unwrap().get_mut("synthetic").unwrap()["effort_levels"] = levels;
        request.thinking = selected;
        assert_eq!(p.prepare(request.clone()).unwrap().payload["reasoning"]["effort"], expected);
    }
    s.model_capabilities.lock().unwrap().get_mut("synthetic").unwrap()["effort_levels"] = json!([]);
    request.thinking = ThinkingLevel::Max;
    assert!(p.prepare(request).unwrap().payload.get("reasoning").is_none());
}
