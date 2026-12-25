//! Signing in and out, more than one account, and logins that cannot be read.

use super::*;

#[tokio::test]
async fn logout_deletes_vault_cancels_pending_and_never_resurrects_old_account() {
    let vault = Arc::new(MemoryVault::default());
    let s = ChatGptSession { storage: vault.clone(), ..Default::default() };
    s.install_locked(tokens("alice")).await.unwrap();
    let old = s.auth().unwrap();
    let cancel = CancellationToken::new();
    *s.pending.lock().unwrap() = Some(cancel.clone());
    s.models.lock().unwrap().push("synthetic-model".into());
    s.logout().await.unwrap();
    assert!(cancel.is_cancelled());
    assert!(vault.slot(CURRENT_SLOT).unwrap().load().unwrap().is_none());
    assert_eq!(s.status().await.unwrap()["logged_in"], false);
    assert!(s.models().is_empty());
    assert_eq!(old.access_token(auth::unix_now()).await.unwrap_err(), AuthError::LoginRequired);
    s.finish_login(&cancel, Ok(tokens("bob")), false).await;
    assert!(vault.slot(CURRENT_SLOT).unwrap().load().unwrap().is_none());
}

#[tokio::test]
async fn restart_loads_vault_and_explicit_account_change_invalidates_old_manager() {
    let vault = MemoryVault::current(tokens("alice"));
    let s = ChatGptSession { storage: vault.clone(), ..Default::default() };
    assert_eq!(s.status().await.unwrap()["logged_in"], true);
    let old = s.auth().unwrap();
    s.install_locked(tokens("bob")).await.unwrap();
    assert_eq!(s.auth().unwrap().account_id(), "bob");
    assert_eq!(old.access_token(auth::unix_now()).await.unwrap_err(), AuthError::LoginRequired);
    assert_eq!(vault.slot(CURRENT_SLOT).unwrap().load().unwrap().unwrap().account_id, "bob");
}

#[tokio::test]
async fn multi_account_slots_dedup_switch_and_delete() {
    let mut alice = tokens("shared-workspace");
    alice.chatgpt_account_user_id = Some("alice".into());
    let vault = MemoryVault::current(alice.clone());
    let s = ChatGptSession { storage: vault.clone(), ..Default::default() };
    s.load().await.unwrap();
    let alice_key = ChatGptSession::key(&alice);
    assert!(vault.load_index().unwrap().is_none());
    let old = s.active().unwrap();
    let mut duplicate = alice.clone();
    duplicate.email = Some("other-email@example.test".into());
    assert_eq!(s.install(duplicate, true).await, Err(AuthError::DuplicateAccount));
    assert_eq!(s.install(tokens("shared-workspace"), true).await, Err(AuthError::DuplicateAccount));
    let mut bob = alice.clone();
    bob.chatgpt_account_user_id = Some("bob".into());
    let bob_key = ChatGptSession::key(&bob);
    s.install(bob, true).await.unwrap();
    let index = vault.load_index().unwrap().unwrap();
    assert_eq!(index.active.as_deref(), Some(alice_key.as_str()));
    assert_eq!(index.accounts[0].slot, CURRENT_SLOT);
    assert_eq!(index.accounts[1].slot, format!("acct-{bob_key}"));
    old.quota
        .lock()
        .unwrap()
        .observe_usage(&json!({"rate_limit":{"primary_window":{"used_percent":34,"limit_window_seconds":18000}}}), 1);
    s.switch_account(&bob_key).await.unwrap();
    assert_eq!(s.current_account_id().as_deref(), Some("bob"));
    assert!(s.quota_snapshot().windows.is_empty());
    assert_eq!(s.quota_snapshot_for_key(&alice_key).unwrap().windows[0].used_percent, 34.0);
    assert_eq!(old.auth.access_token(auth::unix_now()).await.unwrap(), "synthetic-access");
    let reopened = ChatGptSession { storage: vault.clone(), ..Default::default() };
    reopened.load().await.unwrap();
    assert_eq!(reopened.active().unwrap().record.key, bob_key);
    // A brand-new session (e.g. immediately after hot-switch before status()/check_chatgpt())
    // must still lazy-load saved vault accounts inside SessionProvider::prepare().
    let fresh_after_hot = Arc::new(ChatGptSession { storage: vault.clone(), ..Default::default() });
    let fresh_provider = fresh_after_hot.provider(None);
    let prep_req = PreparedRequest {
        session_id: "s".into(),
        run_id: "r".into(),
        step_id: "p".into(),
        provider_id: "chatgpt".into(),
        model_id: "synthetic-model".into(),
        tier: harness_types::Tier::Low,
        thinking: harness_types::ThinkingLevel::Low,
        quota_bucket_id: native::QUOTA_BUCKET.into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 16,
    };
    let prep_res = fresh_provider.prepare(prep_req);
    #[cfg(feature = "chatgpt-experimental")]
    prep_res.expect("prepare() must load saved accounts even if status() has not run yet");
    #[cfg(not(feature = "chatgpt-experimental"))]
    let _ = prep_res;
    assert_eq!(fresh_after_hot.active().unwrap().record.key, bob_key);
    for account in &s.accounts.lock().unwrap().entries {
        account.usage_attempt.store(auth::unix_now(), Ordering::Release);
    }
    let status = s.status().await.unwrap();
    assert_eq!(status["accounts"][0]["quota"]["windows"][0]["used_percent"], 34.0);
    assert_eq!(status["accounts"][1]["active"], true);
    let removed = s.auth().unwrap();
    s.delete_account(&bob_key).await.unwrap();
    assert!(vault.slot(&format!("acct-{bob_key}")).unwrap().load().unwrap().is_none());
    assert_eq!(removed.access_token(auth::unix_now()).await, Err(AuthError::LoginRequired));
    assert!(Arc::ptr_eq(&old.auth, &s.auth().unwrap()));
    assert_eq!(s.quota_snapshot().windows[0].used_percent, 34.0);
    s.delete_account(&alice_key).await.unwrap();
    assert!(s.auth().is_err());
    assert!(vault.slot(CURRENT_SLOT).unwrap().load().unwrap().is_none());
}

/// A restart over the same vault, without usage requests.
async fn reopen(vault: &Arc<MemoryVault>) -> ChatGptSession {
    let s = ChatGptSession { storage: vault.clone(), ..Default::default() };
    s.load().await.expect("one unreadable login must not block the others");
    for a in &s.accounts.lock().unwrap().entries {
        a.usage_attempt.store(auth::unix_now(), Ordering::Release);
    }
    s
}

async fn needs_login(s: &ChatGptSession) -> Vec<bool> {
    let status = s.status().await.unwrap();
    status["accounts"].as_array().unwrap().iter().map(|a| a["needs_login"] == true).collect()
}

#[tokio::test]
async fn an_unreadable_login_is_marked_and_the_others_stay_usable() {
    let vault = saved(&["alice", "bob"]).await;
    vault.fail_reads(CURRENT_SLOT, usize::MAX);
    let s = reopen(&vault).await;
    assert_eq!(needs_login(&s).await, [true, false]);
    assert!(s.local_account_ready().await);
    // Discovery starts on the active account and must move on to the readable one.
    let bob = s.accounts.lock().unwrap().entries[1].clone();
    bob.auth.invalidate().await; // ends the attempt before any network access
    assert_eq!(s.discover().await, Err(AuthError::LoginRequired));
    assert_eq!(s.current_account_id().as_deref(), Some("bob"));
    // The index was just rewritten. Nothing of the marked account is lost.
    assert_eq!(vault.load_index().unwrap().unwrap().accounts.len(), 2);
    vault.fail_reads(CURRENT_SLOT, 0);
    assert_eq!(vault.slot(CURRENT_SLOT).unwrap().load().unwrap().unwrap().account_id, "alice");
    assert_eq!(needs_login(&reopen(&vault).await).await, [false, false]);
}

#[tokio::test]
async fn a_login_replaced_while_it_is_read_is_not_marked() {
    let vault = saved(&["alice", "bob"]).await;
    vault.fail_reads(CURRENT_SLOT, 1);
    let s = reopen(&vault).await;
    assert_eq!(needs_login(&s).await, [false, false]);
    assert_eq!(s.auth().unwrap().account_id(), "alice");
}

#[tokio::test]
async fn a_marked_account_recovers_when_chosen_or_signed_in_again() {
    let vault = saved(&["alice", "bob"]).await;
    let key = ChatGptSession::key(&tokens("bob"));
    let slot = format!("acct-{key}");
    vault.fail_reads(&slot, usize::MAX);
    let s = reopen(&vault).await;
    // Still unreadable: refuse, and keep the working account active.
    assert_eq!(s.switch_account(&key).await, Err(AuthError::KeyringUnavailable));
    assert_eq!(s.current_account_id().as_deref(), Some("alice"));
    vault.fail_reads(&slot, 0);
    s.switch_account(&key).await.unwrap();
    assert_eq!(needs_login(&s).await, [false, false]);
    assert_eq!(s.auth().unwrap().access_token(auth::unix_now()).await.unwrap(), "synthetic-access");

    vault.fail_reads(&slot, usize::MAX);
    let s = reopen(&vault).await;
    let mut again = tokens("bob");
    again.access_token = "new-access".into();
    assert_eq!(s.install(again, true).await, Ok(()));
    assert_eq!(needs_login(&s).await, [false, false]);
    assert_eq!(s.auth().unwrap().access_token(auth::unix_now()).await.unwrap(), "new-access");
    assert_eq!(s.install(tokens("bob"), true).await, Err(AuthError::DuplicateAccount));
    // A login the backend rejected is replaced the same way.
    s.active().unwrap().needs_login.store(true, Ordering::Release);
    assert_eq!(s.install(tokens("bob"), true).await, Ok(()));
    assert_eq!(needs_login(&s).await, [false, false]);

    vault.fail_reads(&slot, usize::MAX);
    let s = reopen(&vault).await;
    s.delete_account(&key).await.unwrap();
    assert_eq!(needs_login(&s).await, [false]);
}

#[tokio::test]
async fn a_hot_candidate_refuses_a_persistent_run_it_cannot_sign_in_for() {
    let vault = saved(&["alice", "bob"]).await;
    let state = || {
        serde_json::from_value(json!({
            "account": ChatGptSession::key(&tokens("alice")), "started_at_ms": quota_now_ms(),
            "policy": {"budget_seconds": 3600, "refresh_seconds": null}
        }))
        .unwrap()
    };
    vault.fail_reads(CURRENT_SLOT, usize::MAX);
    assert!(!reopen(&vault).await.restore_hot_persistent("run", state()).await);
    vault.fail_reads(CURRENT_SLOT, 0);
    assert!(reopen(&vault).await.restore_hot_persistent("run", state()).await);
}

#[tokio::test]
async fn credits_fallback_survives_lazy_vault_load() {
    let vault = Arc::new(MemoryVault::default());
    {
        let writer = ChatGptSession { storage: vault.clone(), ..Default::default() };
        writer.install(tokens("alice"), true).await.unwrap();
    }
    let session = ChatGptSession { storage: vault, ..Default::default() };
    // Configured at server startup before the first lazy vault load.
    session.set_credits_fallback(true);
    assert!(session.accounts.lock().unwrap().credits_fallback);
    session.load().await.unwrap();
    assert!(
        session.accounts.lock().unwrap().credits_fallback,
        "load() must preserve runtime-configured credits_fallback"
    );
}
