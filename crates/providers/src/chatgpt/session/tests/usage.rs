//! Quota and model requests.

use super::*;
use crate::scripted_api::{header, ScriptedApi};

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
    let api = ScriptedApi::new([("401 Unauthorized", "{}"), ("200 OK", r#"{"plan_type":"pro"}"#)]).await;
    let current = tokens("alice");
    let account = current.account_id.clone();
    let keyring = Arc::new(Memory(Mutex::new(Some(current.clone())), Default::default()));
    let auth = AuthManager::new(true, current.issuer.clone(), account, keyring, Arc::new(Renews)).unwrap();
    assert_eq!(native::get_json(&auth, &format!("{}/usage", api.url)).await.unwrap(), json!({ "plan_type": "pro" }));
    let requests = api.requests().await;
    let used: Vec<_> = requests.iter().filter_map(|request| header(request, "authorization")).collect();
    assert_eq!(used, [format!("Bearer {}", current.access_token), "Bearer renewed-access".into()]);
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
