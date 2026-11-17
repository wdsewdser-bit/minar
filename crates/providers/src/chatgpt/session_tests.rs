use super::*;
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
    assert!(p.prepare(request).is_ok());
}
