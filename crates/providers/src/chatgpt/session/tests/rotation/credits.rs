//! Paid credits, used once every subscription is used up.

use super::*;
use crate::chatgpt::quota::QuotaSnapshot;

fn sample_credits(account: &Account, credits: Value) {
    account.quota.lock().unwrap().observe_usage(&json!({"credits": credits}), quota_now_ms());
}

#[tokio::test]
async fn credits_fallback_off_keeps_full_accounts_stopped() {
    let (s, http) = fixture(vec![]).await;
    let entries = s.accounts.lock().unwrap().entries.clone();
    for a in &entries {
        sample_usage(a, 100, quota_now_ms());
    }
    sample_credits(&entries[1], json!({"has_credits": true, "unlimited": false, "balance": "12"}));
    assert!(!s.has_available_account());
    assert!(matches!(start(&s).await, Err(ProviderError::RateLimited { .. })));
    assert!(http.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn credits_fallback_uses_credit_account_then_returns_to_subscription() {
    let (s, http) = fixture(vec![]).await;
    s.set_credits_fallback(true);
    let entries = s.accounts.lock().unwrap().entries.clone();
    for a in &entries {
        sample_usage(a, 100, quota_now_ms());
    }
    sample_credits(&entries[1], json!({"has_credits": true, "unlimited": false, "balance": "12"}));
    assert!(s.has_available_account());
    assert!(!s.active_can_go_on_with_credits(), "alice has none");
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["bob"]);
    assert!(s.active_on_credits() && s.active_can_go_on_with_credits());
    let status = s.status().await.unwrap();
    assert_eq!(status["accounts"][1]["using_credits"], true);
    // Still no subscription headroom: stay on the credit account.
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["bob", "bob"]);
    // Subscription quota recovers on the other account: next request switches back.
    sample_usage(&entries[0], 15, quota_now_ms());
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["bob", "bob", "alice"]);
    assert!(!s.active_on_credits());
}

#[tokio::test]
async fn persistent_handoff_goes_to_credits_then_back_to_recovered_subscription() {
    let confirm = |_| async { Ok(persistent_catalog()) };
    let blocked = Default::default();
    // Switch off: every account full means no handoff target, as before.
    let (s, _) = fixture(vec![]).await;
    let entries = s.accounts.lock().unwrap().entries.clone();
    for a in &entries {
        sample_usage(a, 100, quota_now_ms());
    }
    sample_credits(&entries[1], json!({"has_credits": true}));
    let alice = entries[0].record.key.clone();
    let bob = entries[1].record.key.clone();
    assert!(s.reserve_with(&alice, 90, &blocked, confirm).await.is_none());
    // Switch on: the source has no credits and nobody has subscription quota -> credit account.
    s.set_credits_fallback(true);
    let reserve = s.reserve_with(&alice, 90, &blocked, confirm).await.unwrap();
    assert_eq!(reserve.target_key(), bob);
    assert!(s.activate_persistent_handoff(reserve).unwrap());
    assert!(s.active_on_credits() && !s.credits_switch_back_ready());
    // No move between credit accounts while the source can still continue on credits.
    assert!(s.reserve_with(&bob, 90, &blocked, confirm).await.is_none());
    // A subscription account recovers: wrap up, then hand off back to it.
    sample_usage(&entries[0], 15, quota_now_ms());
    assert!(s.credits_switch_back_ready());
    let reserve = s.reserve_with(&bob, 90, &blocked, confirm).await.unwrap();
    assert_eq!(reserve.target_key(), alice);
    assert!(s.activate_persistent_handoff(reserve).unwrap());
    assert!(!s.active_on_credits());
}

#[tokio::test]
async fn rejection_despite_credits_marks_credits_unavailable() {
    let (s, http) = fixture(vec![]).await;
    s.set_credits_fallback(true);
    let entries = s.accounts.lock().unwrap().entries.clone();
    for a in &entries {
        sample_usage(a, 100, quota_now_ms());
    }
    sample_credits(&entries[1], json!({"has_credits": true, "balance": "3"}));
    assert!(s.has_available_account());
    s.deny_credits(&entries[1], "HTTP 429 {\"quota_exhausted\":true}", Some(600_000));
    assert!(!entries[1].credits_ok(quota_now_ms()));
    assert!(!s.has_available_account());
    assert!(matches!(start(&s).await, Err(ProviderError::RateLimited { .. })));
    assert!(http.sent.lock().unwrap().is_empty());
    // Switch off: deny is a no-op.
    let (s2, _) = fixture(vec![]).await;
    let e2 = s2.accounts.lock().unwrap().entries.clone();
    sample_credits(&e2[1], json!({"has_credits": true}));
    s2.deny_credits(&e2[1], "HTTP 429 {}", None);
    assert_eq!(e2[1].credits_denied_until.load(Ordering::Acquire), 0);
}

#[tokio::test]
async fn credits_fallback_stops_without_known_credits() {
    let (s, http) = fixture(vec![]).await;
    s.set_credits_fallback(true);
    let entries = s.accounts.lock().unwrap().entries.clone();
    for a in &entries {
        sample_usage(a, 100, quota_now_ms());
    }
    // alice: explicitly none; bob: only an unknown flag (balance without has_credits).
    sample_credits(&entries[0], json!({"has_credits": false, "unlimited": false, "balance": "0"}));
    sample_credits(&entries[1], json!({"balance": "7"}));
    assert!(!s.has_available_account() && !s.can_rotate_to_another_account());
    assert!(matches!(start(&s).await, Err(ProviderError::RateLimited { .. })));
    assert!(http.sent.lock().unwrap().is_empty());
}

#[test]
fn credits_snapshot_parses_headers_and_usage_body_with_unknown_fields() {
    let mut q = QuotaSnapshot::default();
    assert!(q.credits.is_none());
    let mut h = reqwest::header::HeaderMap::new();
    h.insert("x-codex-credits-has-credits", "True".parse().unwrap());
    h.insert("x-codex-credits-unlimited", "false".parse().unwrap());
    h.insert("x-codex-credits-balance", "41.5".parse().unwrap());
    q.observe(&h, 10);
    let c = q.credits.clone().unwrap();
    assert!(c.usable() && c.unlimited == Some(false) && c.balance.as_deref() == Some("41.5"));
    q.observe_usage(&json!({"credits": {"has_credits": false}}), 20);
    assert_eq!(q.credits.as_ref().unwrap().has_credits, Some(false));
    assert!(!q.credits.as_ref().unwrap().usable());
    q.observe_usage(&json!({"credits": {"has_credits": true}}), 5); // older sample ignored
    assert_eq!(q.credits.as_ref().unwrap().has_credits, Some(false));
    let mut none = QuotaSnapshot::default();
    none.observe_usage(&json!({"credits": null}), 1);
    none.observe(&reqwest::header::HeaderMap::new(), 1);
    assert!(none.credits.is_none());
}
