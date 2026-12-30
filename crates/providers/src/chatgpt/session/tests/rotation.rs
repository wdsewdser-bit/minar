//! The move to the next account at a limit.

mod credits;
mod persistent_level;

use super::*;
use crate::{HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport, HttpTransportError};

#[derive(Default)]
struct Upstream {
    sent: Mutex<Vec<String>>,
    tiers: Mutex<Vec<Option<String>>>,
    lite: Mutex<Vec<bool>>,
    affinity: Mutex<Vec<Vec<(String, String)>>>,
    fail: Vec<&'static str>,
}

struct Empty;

impl futures_core::Stream for Empty {
    type Item = Result<bytes::Bytes, ProviderError>;
    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::task::Poll::Ready(None)
    }
}

impl HttpTransport for Upstream {
    fn post_sse(
        &self,
        req: HttpRequestSpec,
        _: CancellationToken,
    ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
        let id = req.headers.iter().find(|(k, _)| k == "chatgpt-account-id").unwrap().1.clone();
        self.sent.lock().unwrap().push(id.clone());
        self.lite.lock().unwrap().push(req.headers.iter().any(|(k, v)| k == persistent::LITE_HEADER && v == "true"));
        self.affinity.lock().unwrap().push(
            req.headers
                .iter()
                .filter(|(k, _)| k == persistent::SESSION_HEADER || k == persistent::CONVERSATION_HEADER)
                .cloned()
                .collect(),
        );
        self.tiers.lock().unwrap().push(req.body.json()["service_tier"].as_str().map(str::to_owned));
        let exhausted = self.fail.contains(&id.as_str());
        Box::pin(async move {
            if exhausted {
                Err(HttpTransportError::Status(HttpStatusFailure {
                    status: 429,
                    retry_after_ms: None,
                    body: r#"{"error":{"type":"usage_limit_reached"}}"#.into(),
                }))
            } else {
                Ok(HttpSseResponse { status: 200, stream: Box::pin(Empty) })
            }
        })
    }
}

async fn fixture(fail: Vec<&'static str>) -> (Arc<ChatGptSession>, Arc<Upstream>) {
    let http = Arc::new(Upstream { fail, ..Default::default() });
    let session = Arc::new(ChatGptSession {
        storage: Arc::new(MemoryVault::default()),
        transport: Some(http.clone()),
        ..Default::default()
    });
    session.install(tokens("alice"), true).await.unwrap();
    session.install(tokens("bob"), true).await.unwrap();
    (session, http)
}

fn request() -> PreparedRequest {
    use harness_types::*;
    PreparedRequest {
        session_id: "s".into(),
        run_id: "r".into(),
        step_id: "p".into(),
        provider_id: "chatgpt".into(),
        model_id: "synthetic".into(),
        tier: Tier::Low,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: native::QUOTA_BUCKET.into(),
        system_layers: vec![],
        messages: vec![],
        tools_schema: json!([]),
        max_output_tokens: 16,
    }
}

async fn start(s: &Arc<ChatGptSession>) -> Result<ModelStream, ProviderError> {
    let p = s.provider(None);
    p.start(p.prepare(request())?, CancellationToken::new()).await
}

#[tokio::test]
async fn capabilities_are_local_and_real_preparations_reuse_the_stream_pool() {
    let (s, http) = fixture(vec![]).await;
    let p = s.provider(None);
    assert!(!p.capabilities().reports_cache_write);
    assert!(s.stream_client.get().is_none());
    assert!(start(&s).await.is_ok());
    let pool = s.stream_client.get().unwrap();
    s.switch_account(&ChatGptSession::key(&tokens("bob"))).await.unwrap();
    assert!(start(&s).await.is_ok());
    assert!(std::ptr::eq(pool, s.stream_client.get().unwrap()));
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob"]);
    assert!(matches!(ProviderError::from(AuthError::Temporary), ProviderError::Transport { retryable: true, .. }));
}

#[tokio::test]
async fn same_user_can_add_personal_and_team_and_fast_tracks_rotation() {
    let http = Arc::new(Upstream { fail: vec!["plus-workspace"], ..Default::default() });
    let vault = Arc::new(MemoryVault::default());
    let s = Arc::new(ChatGptSession { storage: vault.clone(), transport: Some(http.clone()), ..Default::default() });
    let mut plus = tokens("plus-workspace");
    plus.chatgpt_account_user_id = Some("same-user".into());
    plus.plan_type = Some("plus".into());
    let mut team = plus.clone();
    team.account_id = "team-workspace".into();
    team.plan_type = Some("team".into());
    team.workspace_name = Some("Example Team".into());
    s.install(plus.clone(), true).await.unwrap();
    s.install(team.clone(), true).await.unwrap();
    assert_ne!(ChatGptSession::key(&plus), ChatGptSession::key(&team));
    assert_eq!(s.install(team.clone(), true).await, Err(AuthError::DuplicateAccount));
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["plus-workspace", "team-workspace"]);
    assert_eq!(*http.tiers.lock().unwrap(), [None, Some("priority".into())]);
    s.set_fast_mode(FastMode::Off).await.unwrap();
    assert!(start(&s).await.is_ok());
    assert_eq!(http.tiers.lock().unwrap().last(), Some(&None));
    s.set_fast_mode(FastMode::All).await.unwrap();
    let reopened = ChatGptSession { storage: vault, ..Default::default() };
    reopened.load().await.unwrap();
    let personal = reopened.accounts.lock().unwrap().entries[0].clone();
    let mut payload = json!({});
    set_service_tier(&mut payload, reopened.uses_fast_tier(&personal));
    assert_eq!(payload, json!({"service_tier":"priority"}));
}

#[tokio::test]
async fn a_keep_alive_repeats_the_account_and_the_tier_that_answered() {
    // Alice is out of quota. Only bob has a team plan, so only his requests are fast.
    let http = Arc::new(Upstream { fail: vec!["alice"], ..Default::default() });
    let storage = Arc::new(MemoryVault::default());
    let s = Arc::new(ChatGptSession { storage, transport: Some(http.clone()), ..Default::default() });
    s.install(tokens("alice"), true).await.unwrap();
    s.install(TokenSet { plan_type: Some("team".into()), ..tokens("bob") }, true).await.unwrap();
    let p = s.provider(None);
    let mut wire = p.prepare(request()).unwrap();
    drop(p.start(wire.clone(), CancellationToken::new()).await.unwrap());

    s.set_fast_mode(FastMode::Off).await.unwrap();
    wire.payload["max_output_tokens"] = json!(1);
    drop(p.start(wire, CancellationToken::new()).await.unwrap());
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob", "bob"]);
    assert_eq!(*http.tiers.lock().unwrap(), [None, Some("priority".into()), Some("priority".into())]);
}

#[tokio::test]
async fn an_answer_ends_the_login_mark_and_an_estimated_limit_that_has_passed() {
    let (s, http) = fixture(vec![]).await;
    s.accounts.lock().unwrap().entries[0].record.cooldown =
        Some(Cooldown { until: quota_now_ms() - 1, attempts: 1, estimated: true });
    s.set_auto_rotate(false).await.unwrap(); // writes the limit to the vault
    let alice = s.accounts.lock().unwrap().entries[0].clone();
    alice.needs_login.store(true, Ordering::Release);
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["alice"]);
    assert!(!alice.needs_login.load(Ordering::Acquire));
    assert!(s.accounts.lock().unwrap().entries[0].record.cooldown.is_none());
    assert!(s.storage.load_index().unwrap().unwrap().accounts[0].cooldown.is_none());
}

#[tokio::test]
async fn requests_that_run_into_the_same_limit_count_once() {
    let (s, _) = fixture(vec![]).await;
    let alice = s.accounts.lock().unwrap().entries[0].clone();
    let refused =
        ProviderError::RateLimited { message: r#"HTTP 429 {"quota_exhausted":true}"#.into(), retry_after_ms: None };
    let mut limits = Vec::new();
    for _ in 0..3 {
        s.on_exhausted(&alice, &refused, true).await.unwrap();
        limits.push(s.accounts.lock().unwrap().entries[0].record.cooldown.unwrap());
    }
    assert!(limits.iter().all(|l| l.attempts == 1 && l.estimated && l.until == limits[0].until));
}

#[tokio::test]
async fn a_prepared_request_is_kept_only_while_it_is_being_started() {
    let (s, _) = fixture(vec![]).await;
    let in_flight = || s.prepared.lock().unwrap().iter().map(|b| b.in_flight).sum::<usize>();
    let p = s.provider(None);
    let wire = p.prepare(request()).unwrap();
    let starting = p.start(wire.clone(), CancellationToken::new());
    assert_eq!(in_flight(), 1);
    drop(starting);
    assert_eq!(in_flight(), 0, "never polled");
    assert!(p.start(wire, CancellationToken::new()).await.is_ok());
    assert_eq!(in_flight(), 0);
}

#[tokio::test]
async fn three_account_rotation_reaches_third_account() {
    let http = Arc::new(Upstream { fail: vec!["alice", "bob"], ..Default::default() });
    let s = Arc::new(ChatGptSession {
        storage: Arc::new(MemoryVault::default()),
        transport: Some(http.clone()),
        ..Default::default()
    });
    s.install(tokens("alice"), true).await.unwrap();
    s.install(tokens("bob"), true).await.unwrap();
    s.install(tokens("carol"), true).await.unwrap();
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob", "carol"]);
}

#[tokio::test]
async fn requests_skip_an_account_whose_login_cannot_be_read() {
    let vault = saved(&["alice", "bob"]).await;
    vault.fail_reads(CURRENT_SLOT, usize::MAX);
    let http = Arc::new(Upstream::default());
    let s = Arc::new(ChatGptSession { storage: vault.clone(), transport: Some(http.clone()), ..Default::default() });
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["bob"]);
    assert_eq!(vault.load_index().unwrap().unwrap().accounts.len(), 2);
}

/// The vault can be busy or locked for a moment. That says nothing about the login.
#[tokio::test]
async fn an_unreadable_vault_does_not_ask_for_a_new_login() {
    let vault = Arc::new(MemoryVault::default());
    let http = Arc::new(Upstream::default());
    let s = Arc::new(ChatGptSession { storage: vault.clone(), transport: Some(http.clone()), ..Default::default() });
    let mut expiring = tokens("alice");
    expiring.expires_at_secs = auth::unix_now() + 20; // so the request reads the vault before it refreshes
    s.install(expiring, true).await.unwrap();
    vault.fail_reads(CURRENT_SLOT, usize::MAX);
    let error = start(&s).await.err().unwrap();
    assert!(matches!(error, ProviderError::Transport { .. }), "{error:?}");
    assert!(!s.active().unwrap().needs_login.load(Ordering::Acquire));
    assert!(http.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn auto_rotation_skips_rejected_login() {
    let (s, http) = fixture(vec![]).await;
    let rejected = s.active().unwrap();
    rejected.auth.invalidate().await;
    assert!(start(&s).await.is_ok());
    assert!(rejected.needs_login.load(Ordering::Acquire));
    assert_eq!(*http.sent.lock().unwrap(), ["bob"]);
}

#[tokio::test]
async fn rotates_and_retries_once_on_quota_exhaustion() {
    let (s, http) = fixture(vec!["alice"]).await;
    let mut stream = start(&s).await.unwrap();
    let index = s.storage.load_index().unwrap().unwrap();
    assert_eq!(index.active, Some(ChatGptSession::key(&tokens("bob"))));
    assert!(index.accounts[0].cooldown.unwrap().estimated);
    // A later menu change cannot relabel a response that already started on Bob.
    s.switch_account(&ChatGptSession::key(&tokens("alice"))).await.unwrap();
    let Some(Ok(harness_types::ModelEvent::NativeItemCaptured { item })) =
        std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await
    else {
        panic!("missing local account marker");
    };
    assert_eq!(item.kind, "metering_account");
    let account_ref = metering_account_ref(&ChatGptSession::key(&tokens("bob")));
    assert_eq!(item.payload, json!({"account_ref": account_ref}));
    assert_ne!(account_ref, ChatGptSession::key(&tokens("bob")));
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob"]);
}

#[tokio::test]
async fn all_cooling_reports_earliest_and_does_not_send_again() {
    let (s, http) = fixture(vec!["alice", "bob"]).await;
    for _ in 0..2 {
        let Err(ProviderError::RateLimited { message, retry_after_ms: Some(delay) }) = start(&s).await else {
            panic!("expected cooldown error");
        };
        assert!(message.contains("earliest recovery") && message.contains("local estimate"));
        assert!((1..=300_000).contains(&delay));
    }
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob"]);
    let bob = ChatGptSession::key(&tokens("bob"));
    s.switch_account(&bob).await.unwrap();
    let index = s.storage.load_index().unwrap().unwrap();
    assert!(index.accounts[0].cooldown.is_some());
    assert!(index.accounts[1].cooldown.is_none());
}

#[tokio::test]
async fn ordinary_request_moves_to_another_account_when_the_window_fills_mid_run() {
    let (s, http) = fixture(vec![]).await;
    assert!(start(&s).await.is_ok());
    let entries = s.accounts.lock().unwrap().entries.clone();
    sample_usage(&entries[0], 100, quota_now_ms());
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob"]);
}

fn observe(s: &ChatGptSession) {
    for (account, used) in s.accounts.lock().unwrap().entries.iter().zip([90, 20]) {
        account.quota.lock().unwrap().observe_usage(
            &json!({"rate_limit":{"primary_window":{"used_percent":used,"limit_window_seconds":18000}}}),
            quota_now_ms(),
        );
    }
}

#[tokio::test]
async fn ninety_percent_switches_only_at_cache_boundary() {
    let (s, http) = fixture(vec![]).await;
    observe(&s);
    assert!(start(&s).await.is_ok());
    s.rotate_at_cache_boundary().await.unwrap();
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob"]);
}

fn persistent_catalog() -> Value {
    json!({"models":[{
        "slug": persistent::MODEL,
        "use_responses_lite": true,
        "supported_reasoning_levels": [{"effort":"max"},{"effort":"persistent"}],
        "model_messages": {"persistent_turn_budget": {"budget_seconds": 86400}}
    }]})
}

fn sample_usage(account: &Account, used: u64, now: i64) {
    account.quota.lock().unwrap().observe_usage(
        &json!({"rate_limit":{"primary_window":{
            "used_percent": used, "limit_window_seconds": 18000, "reset_at": now/1000 + 3600
        }}}),
        now,
    );
}

#[tokio::test]
async fn auto_rotation_prefers_fresh_headroom_and_invalidates_previous_catalog() {
    let (s, http) = fixture(vec!["alice"]).await;
    for id in ["full", "busy", "fresh", "tie", "old"] {
        s.install(tokens(id), true).await.unwrap();
    }
    let entries = s.accounts.lock().unwrap().entries.clone();
    let now = quota_now_ms();
    for (a, used) in entries[2..].iter().zip([100, 84, 21, 21, 1]) {
        sample_usage(a, used, if used == 1 { now - 301_000 } else { now });
    }
    let rotations = s.subscribe_rotations();
    s.discover_with(|_| async { Ok(persistent_catalog()) }).await.unwrap();
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["alice", "fresh"]);
    assert!(rotations.has_changed().unwrap());
    assert!(s.models().is_empty());
    assert!(s.persistent_policy_for(&entries[0]).is_none());
}

#[tokio::test]
async fn full_accounts_do_not_count_as_usable_or_trigger_another_send() {
    let (s, http) = fixture(vec![]).await;
    let entries = s.accounts.lock().unwrap().entries.clone();
    for account in &entries {
        sample_usage(account, 100, quota_now_ms());
    }
    assert!(!s.has_available_account() && !s.can_rotate_to_another_account());
    assert!(matches!(start(&s).await, Err(ProviderError::RateLimited { .. })));
    assert!(http.sent.lock().unwrap().is_empty());
    sample_usage(&entries[1], 15, quota_now_ms());
    assert!(s.has_available_account() && s.can_rotate_to_another_account());
    assert!(start(&s).await.is_ok());
    assert_eq!(*http.sent.lock().unwrap(), ["bob"]);
}

#[tokio::test]
async fn disabled_rotation_leaves_active_and_cooldown_unchanged() {
    let (s, http) = fixture(vec!["alice"]).await;
    s.set_auto_rotate(false).await.unwrap();
    observe(&s);
    s.rotate_at_cache_boundary().await.unwrap();
    assert!(matches!(start(&s).await, Err(ProviderError::RateLimited { .. })));
    assert_eq!(*http.sent.lock().unwrap(), ["alice"]);
    let index = s.storage.load_index().unwrap().unwrap();
    assert!(!index.auto_rotate);
    assert_eq!(index.active, Some(ChatGptSession::key(&tokens("alice"))));
    assert!(index.accounts.iter().all(|a| a.cooldown.is_none()));
}

#[tokio::test]
async fn the_window_that_codex_uses_by_default_is_not_the_limit_of_a_model() {
    let (s, _) = fixture(vec![]).await;
    let catalog = json!({"models":[
        {"slug": "gpt-6.3-astra", "context_window": 272_000, "max_context_window": 872_000},
        {"slug": "gpt-6-luna", "context_window": 272_000}
    ]});
    s.discover_with(|_| async { Ok(catalog) }).await.unwrap();
    let models = s.thinking_capabilities();
    assert_eq!(models["gpt-6.3-astra"]["context_window"], 872_000);
    assert_eq!(models["gpt-6-luna"]["context_window"], 272_000, "without a larger one it is all that is known");
}
