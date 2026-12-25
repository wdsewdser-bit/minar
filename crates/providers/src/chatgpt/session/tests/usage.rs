//! Quota and model requests.

use super::*;

/// Answers every refresh with the same new token.
struct Renews;

impl OAuthTransport for Renews {
    fn exchange(&self, _: CodeExchange) -> BoxFuture<Result<TokenSet, AuthError>> {
        unreachable!("nobody signs in")
    }
    fn refresh(&self, previous: TokenSet) -> BoxFuture<Result<TokenSet, AuthError>> {
        Box::pin(std::future::ready(Ok(TokenSet { access_token: "renewed-access".into(), ..previous })))
    }
}

#[tokio::test]
async fn quota_and_models_are_read_with_a_new_token_when_the_current_one_is_refused() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/usage", server.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let mut used = Vec::new();
        for (status, body) in [("401 Unauthorized", "{}"), ("200 OK", r#"{"plan_type":"pro"}"#)] {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let request = String::from_utf8(request).unwrap();
            used.push(request.lines().find_map(|line| line.strip_prefix("authorization: ")).unwrap().to_owned());
            let head = format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
            socket.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
        }
        used
    });
    let current = tokens("alice");
    let account = current.account_id.clone();
    let keyring = Arc::new(Memory(Mutex::new(Some(current.clone())), Default::default()));
    let auth = AuthManager::new(true, current.issuer.clone(), account, keyring, Arc::new(Renews)).unwrap();
    assert_eq!(native::get_json(&auth, &url).await.unwrap(), json!({ "plan_type": "pro" }));
    assert_eq!(served.await.unwrap(), [format!("Bearer {}", current.access_token), "Bearer renewed-access".into()]);
}

#[tokio::test]
async fn refresh_usage_for_key_does_not_spin_when_throttled_without_inflight() {
    let session = ChatGptSession { storage: Arc::new(MemoryVault::default()), ..Default::default() };
    session.install(tokens("alice"), true).await.unwrap();
    let account = session.accounts.lock().unwrap().entries[0].clone();
    let key = account.record.key.clone();
    // Simulate a recent failed attempt inside the 60s throttle window with no in-flight refresh.
    account.usage_attempt.store(auth::unix_now(), Ordering::Release);
    account.usage_refresh_in_flight.store(false, Ordering::Release);
    timeout(Duration::from_secs(30), session.refresh_usage_for_key(&key))
        .await
        .expect("refresh_usage_for_key must return immediately instead of spinning forever");
}
