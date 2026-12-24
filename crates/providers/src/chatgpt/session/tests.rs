use std::sync::atomic::Ordering;

use harness_types::{PreparedRequest, ProviderError};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::{timeout, Duration};

use super::accounts::quota_now_ms;
use super::provider::{metering_account_ref, set_service_tier, PreparedBinding, SessionProvider};
use super::*;
use crate::chatgpt::adapter::{ChatGptConfig, ChatGptProvider};
use crate::chatgpt::auth::{self, AuthManager, OAuthTransport};
use crate::chatgpt::keyring::{AccountIndex, Cooldown, TokenKeyring, CURRENT_SLOT};
use crate::chatgpt::oauth::CodeExchange;
use crate::chatgpt::{native, TokenSet};
use crate::{BoxFuture, ModelStream, RequestProvider};

#[cfg(feature = "chatgpt-experimental")]
mod rotation {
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
            self.lite
                .lock()
                .unwrap()
                .push(req.headers.iter().any(|(k, v)| k == persistent::LITE_HEADER && v == "true"));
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
        let s =
            Arc::new(ChatGptSession { storage: vault.clone(), transport: Some(http.clone()), ..Default::default() });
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
        let s =
            Arc::new(ChatGptSession { storage: vault.clone(), transport: Some(http.clone()), ..Default::default() });
        assert!(start(&s).await.is_ok());
        assert_eq!(*http.sent.lock().unwrap(), ["bob"]);
        assert_eq!(vault.load_index().unwrap().unwrap().accounts.len(), 2);
    }

    /// The vault can be busy or locked for a moment. That says nothing about the login.
    #[tokio::test]
    async fn an_unreadable_vault_does_not_ask_for_a_new_login() {
        let vault = Arc::new(MemoryVault::default());
        let http = Arc::new(Upstream::default());
        let s =
            Arc::new(ChatGptSession { storage: vault.clone(), transport: Some(http.clone()), ..Default::default() });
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
    async fn persistent_is_native_and_does_not_rotate_or_replace_max() {
        use crate::chatgpt::persistent::{Policy, MODEL};
        use harness_types::*;
        let (s, http) = fixture(vec!["alice"]).await;
        let account_key = ChatGptSession::key(&tokens("alice"));
        let p = s.provider(None);
        let mut request = PreparedRequest {
            session_id: "s".into(),
            run_id: "r".into(),
            step_id: "one".into(),
            provider_id: "chatgpt".into(),
            model_id: MODEL.into(),
            tier: Tier::XHigh,
            thinking: ThinkingLevel::Persistent,
            quota_bucket_id: native::QUOTA_BUCKET.into(),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 16,
        };
        assert!(p.prepare(request.clone()).is_err());
        assert!(http.sent.lock().unwrap().is_empty());
        s.model_capabilities.lock().unwrap().insert(MODEL.into(), json!({"effort_levels":["low","max"]}));
        *s.persistent_policy.lock().unwrap() =
            Some((account_key, Policy { budget_seconds: 86_400, refresh_seconds: Some(43_200) }));
        assert_eq!(s.thinking_capabilities()[MODEL]["native_persistent"], true);
        let first = p.prepare(request.clone()).unwrap();
        assert_eq!(first.payload["reasoning"], json!({"effort":"disabled","context":"all_turns","summary":"auto"}));
        request.step_id = "two".into();
        let followup = p.prepare(request.clone()).unwrap();
        assert_eq!(first.payload["input"][0], followup.payload["input"][0]);
        // Step 2 appends reasoning/tool history; everything before the trailing deadline must be a byte-stable prefix.
        let mut later = request.clone();
        later.step_id = "three".into();
        let msg = |role, blocks, native_items| Message {
            id: "m".into(),
            seq: 1,
            role,
            blocks,
            extracted_notes: vec![],
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::User { device_id: "d".into() },
            is_pinned: false,
            complete: true,
            native_items,
        };
        request.messages = vec![msg(Role::User, vec![Block::Text { text: "hi".into() }], vec![])];
        later.messages = vec![
            request.messages[0].clone(),
            msg(
                Role::Assistant,
                vec![Block::ToolUse { call_id: "c1".into(), name: "read".into(), input: json!({}), rationale: None }],
                vec![NativeItem {
                    backend: "responses".into(),
                    kind: "reasoning".into(),
                    payload: json!({"id":"rs_1","summary":[],"encrypted_content":"AAAA"}),
                }],
            ),
            msg(
                Role::Tool,
                vec![Block::ToolResult {
                    call_id: "c1".into(),
                    content: "saved".into(),
                    images: vec![],
                    is_error: false,
                    artifact_ref: None,
                }],
                vec![],
            ),
        ];
        let (a, b) = (p.prepare(request.clone()).unwrap(), p.prepare(later).unwrap());
        let (ia, ib) = (a.payload["input"].as_array().unwrap(), b.payload["input"].as_array().unwrap());
        assert_eq!(&ia[..ia.len() - 1], &ib[..ia.len() - 1]);
        assert!(ib.iter().any(|i| i["type"] == "reasoning" && i["encrypted_content"] == "AAAA"));
        assert!(ib.iter().any(|i| i["type"] == "function_call" && i["namespace"] == "functions"));
        assert!(matches!(p.start(followup, CancellationToken::new()).await, Err(ProviderError::RateLimited { .. })));
        assert_eq!(*http.sent.lock().unwrap(), ["alice"]);
        assert_eq!(*http.lite.lock().unwrap(), [true]);
        assert_eq!(
            http.affinity.lock().unwrap()[0],
            [("session_id".to_string(), "s".to_string()), ("conversation_id".to_string(), "s".to_string())]
        );
        request.thinking = ThinkingLevel::Max;
        assert_eq!(p.prepare(request.clone()).unwrap().payload["reasoning"]["effort"], "max");
        request.thinking = ThinkingLevel::Persistent;
        request.model_id = "gpt-6.2-astra".into();
        assert!(p.prepare(request).is_err());
    }

    #[tokio::test]
    async fn persistent_request_stops_before_sending_once_the_window_is_full() {
        use crate::chatgpt::persistent::{Policy, MODEL};
        use harness_types::*;
        let (s, http) = fixture(vec!["alice"]).await;
        let account_key = ChatGptSession::key(&tokens("alice"));
        let p = s.provider(None);
        let request = PreparedRequest {
            session_id: "s".into(),
            run_id: "r".into(),
            step_id: "one".into(),
            provider_id: "chatgpt".into(),
            model_id: MODEL.into(),
            tier: Tier::XHigh,
            thinking: ThinkingLevel::Persistent,
            quota_bucket_id: native::QUOTA_BUCKET.into(),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 16,
        };
        s.model_capabilities.lock().unwrap().insert(MODEL.into(), json!({"effort_levels":["low","max"]}));
        *s.persistent_policy.lock().unwrap() =
            Some((account_key, Policy { budget_seconds: 86_400, refresh_seconds: Some(43_200) }));
        let wire = p.prepare(request).unwrap();
        let entries = s.accounts.lock().unwrap().entries.clone();
        sample_usage(&entries[0], 100, quota_now_ms());
        let Err(ProviderError::RateLimited { message, retry_after_ms: Some(delay) }) =
            p.start(wire, CancellationToken::new()).await
        else {
            panic!("full window must stop the run");
        };
        assert!(message.contains("\"quota_exhausted\":true") && message.contains("reset_at_ms"), "{message}");
        assert!(delay > 0);
        assert!(http.sent.lock().unwrap().is_empty());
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

    #[tokio::test]
    async fn persistent_handoff_starts_a_fresh_lite_run_only_after_confirmed_eligible_reserve() {
        use crate::chatgpt::persistent::MODEL;
        use harness_types::*;
        let (s, http) = fixture(vec!["alice"]).await;
        observe(&s);
        s.discover_with(|_| async { Ok(persistent_catalog()) }).await.unwrap();
        let mut request = PreparedRequest {
            session_id: "same-session".into(),
            run_id: "old".into(),
            step_id: "start".into(),
            provider_id: "chatgpt".into(),
            model_id: MODEL.into(),
            tier: Tier::XHigh,
            thinking: ThinkingLevel::Persistent,
            quota_bucket_id: native::QUOTA_BUCKET.into(),
            system_layers: vec![],
            messages: vec![],
            tools_schema: json!([]),
            max_output_tokens: 16,
        };
        let p = s.provider(None);
        let first = p.prepare(request.clone()).unwrap();
        assert!(matches!(p.start(first, CancellationToken::new()).await, Err(ProviderError::RateLimited { .. })));
        let old = s.current_account_key().unwrap();
        let new = ChatGptSession::key(&tokens("bob"));
        let blocked = Default::default();
        assert_eq!(s.persistent_account_key("old"), Some(old.clone()));
        assert!(s.reserve_with(&old, 90, &blocked, |_| async { Ok(json!({"models":[]})) }).await.is_none());
        assert!(s.reserve_with(&old, 90, &blocked, |_| async { Err(AuthError::Temporary) }).await.is_none());
        assert!(s
            .reserve_with(&old, 90, &[new.clone()].into_iter().collect(), |_| async { Ok(persistent_catalog()) })
            .await
            .is_none());
        assert!(s.reserve_with(&old, 20, &blocked, |_| async { Ok(persistent_catalog()) }).await.is_none());
        let reserve = s.reserve_with(&old, 90, &blocked, |_| async { Ok(persistent_catalog()) }).await.unwrap();
        assert_eq!(reserve.target_key(), new);
        assert_eq!(s.current_account_key().as_ref(), Some(&old));
        assert_eq!(*http.sent.lock().unwrap(), ["alice"]);
        assert!(s.activate_persistent_handoff(reserve).unwrap());
        assert!(s.persistent_target_ready(&new));
        assert!(p.prepare(request.clone()).is_err(), "never move or replay the old run");
        assert_eq!(s.persistent_account_key("old"), Some(old));
        request.run_id = "fresh".into();
        let message = |role: &str, text: &str, backend: &str, kind: &str, payload: Value| -> Message {
            serde_json::from_value(json!({
                "id":role,"seq":0,"role":role,"blocks":[{"type":"text","text":text}],
                "source":{"kind":"core_synthetic"},"extracted_notes":[],"skeletal_summary":"",
                "is_pinned":false,"complete":true,"native_items":[{"backend":backend,"kind":kind,"payload":payload}]
            }))
            .unwrap()
        };
        request.messages = vec![
            message(
                "assistant",
                "progress checkpoint",
                "responses",
                "reasoning",
                json!({"encrypted_content":"OLD-OPAQUE-ITEM"}),
            ),
            message(
                "user",
                "continue from checkpoint",
                "harness",
                "job_notification",
                json!({"kind":"quota.resume","persistent_handoff": {"to":format!("gpt:{new}")}}),
            ),
        ];
        let mut changed = request.clone();
        changed.messages[1].native_items[0].payload["persistent_handoff"]["to"] = json!("gpt:changed");
        assert!(p.prepare(changed).is_err());
        let mut downgraded = request.clone();
        downgraded.thinking = ThinkingLevel::Max;
        assert!(p.prepare(downgraded).is_err());
        assert!(!s.is_persistent_run("fresh"));
        let fresh = p.prepare(request).unwrap();
        assert!(fresh.payload.to_string().contains("progress checkpoint"));
        assert!(!fresh.payload.to_string().contains("OLD-OPAQUE-ITEM"));
        assert!(persistent::is_wire(&fresh.payload));
        assert_eq!(s.persistent_account_key("fresh"), Some(new));
        assert!(p.start(fresh, CancellationToken::new()).await.is_ok());
        assert_eq!(*http.sent.lock().unwrap(), ["alice", "bob"]);
        assert_eq!(*http.lite.lock().unwrap(), [true, true]);
    }

    #[tokio::test]
    async fn persistent_reservation_loses_to_manual_changes_cooldown_and_auto_rotate_off() {
        let (s, http) = fixture(vec![]).await;
        let old = s.current_account_key().unwrap();
        let new = ChatGptSession::key(&tokens("bob"));
        let blocked = Default::default();
        let confirm = |_| async { Ok(persistent_catalog()) };
        assert!(s.reserve_with(&old, 90, &blocked, confirm).await.is_none(), "quota unknown");
        observe(&s);
        let reserve = s.reserve_with(&old, 90, &blocked, confirm).await.unwrap();
        s.switch_account(&new).await.unwrap();
        s.switch_account(&old).await.unwrap();
        assert!(!s.activate_persistent_handoff(reserve).unwrap());
        let reserve = s.reserve_with(&old, 90, &blocked, confirm).await.unwrap();
        s.set_auto_rotate(false).await.unwrap();
        assert!(!s.activate_persistent_handoff(reserve).unwrap());
        assert!(s.reserve_with(&old, 90, &blocked, confirm).await.is_none());
        s.set_auto_rotate(true).await.unwrap();
        let reserve = s.reserve_with(&old, 90, &blocked, confirm).await.unwrap();
        s.accounts.lock().unwrap().entries[1].record.cooldown =
            Some(Cooldown { until: quota_now_ms() + 60_000, estimated: false, attempts: 0 });
        assert!(!s.activate_persistent_handoff(reserve).unwrap());
        assert_eq!(s.current_account_key(), Some(old));
        assert!(http.sent.lock().unwrap().is_empty());
    }

    fn persistent_catalog() -> Value {
        json!({"models":[{
            "slug": persistent::MODEL,
            "use_responses_lite": true,
            "supported_reasoning_levels": [{"effort":"max"},{"effort":"persistent"}],
            "model_messages": {"persistent_turn_budget": {"budget_seconds": 86400}}
        }]})
    }

    #[tokio::test]
    async fn discovery_transient_failure_preserves_confirmed_policy_only_for_same_login() {
        let (s, _) = fixture(vec![]).await;
        let alice = s.active().unwrap();
        assert_eq!(s.discover_with(|_| async { Err(AuthError::Temporary) }).await, Err(AuthError::Temporary));
        assert!(s.persistent_policy_for(&alice).is_none());
        s.discover_with(|_| async { Ok(persistent_catalog()) }).await.unwrap();
        let deadline = s.persistent_deadline(&alice, "same-run").unwrap();
        assert_eq!(s.discover_with(|_| async { Err(AuthError::Temporary) }).await, Err(AuthError::Temporary));
        assert_eq!(deadline, s.persistent_deadline(&alice, "same-run").unwrap());
        s.discover_with(|_| async { Ok(json!({"models":[{"slug":"regular"}]})) }).await.unwrap();
        assert!(s.persistent_policy_for(&alice).is_none());
        s.discover_with(|_| async { Ok(persistent_catalog()) }).await.unwrap();
        assert_eq!(s.discover_with(|_| async { Err(AuthError::LoginRequired) }).await, Err(AuthError::LoginRequired));
        assert!(s.persistent_policy_for(&alice).is_none());
        assert!(s.models().is_empty());
        s.switch_account(&ChatGptSession::key(&tokens("bob"))).await.unwrap();
        assert!(!s.can_rotate_to_another_account(), "rejected login is ineligible");
    }

    #[tokio::test]
    async fn late_catalog_cannot_overwrite_switch_or_a_more_recent_refresh() {
        let (s, _) = fixture(vec![]).await;
        for switch in [false, true] {
            let (hold, release) = tokio::sync::oneshot::channel();
            let mut pending = std::pin::pin!(s.discover_with(|_| async move {
                release.await.unwrap();
                Ok(persistent_catalog())
            }));
            assert!(matches!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(std::future::Future::poll(pending.as_mut(), cx)))
                    .await,
                std::task::Poll::Pending
            ));
            assert!(s.operation.try_lock().is_ok(), "account control held by network I/O");
            if switch {
                s.switch_account(&ChatGptSession::key(&tokens("bob"))).await.unwrap();
            }
            s.discover_with(|_| async { Ok(json!({"models":[{"slug":"current"}]})) }).await.unwrap();
            hold.send(()).unwrap();
            assert_eq!(pending.await, Err(AuthError::DiscoverySuperseded));
            assert_eq!(s.models(), ["current"]);
            assert!(s.persistent_policy_for(&s.active().unwrap()).is_none());
        }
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
        assert!(start(&s).await.is_ok());
        assert_eq!(*http.sent.lock().unwrap(), ["bob"]);
        assert!(s.active_on_credits());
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
}

#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn keepalive_replays_original_account_wire_after_real_request() {
    use crate::{ByteChunkStream, HttpRequestSpec, HttpSseResponse, HttpTransport, HttpTransportError};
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
    struct Http(Mutex<Vec<Value>>);
    impl HttpTransport for Http {
        fn post_sse(
            &self,
            request: HttpRequestSpec,
            _: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            self.0.lock().unwrap().push(request.body.json());
            Box::pin(async {
                Ok(HttpSseResponse{stream:Box::pin(BytesOnce(Some(bytes::Bytes::from_static(b"event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":8000,\"output_tokens\":1,\"input_tokens_details\":{\"cached_tokens\":7900}}}}\n\n")))) as ByteChunkStream,status:200})
            })
        }
    }
    let session = Arc::new(ChatGptSession { storage: Arc::new(MemoryVault::default()), ..Default::default() });
    session.install_locked(tokens("alice")).await.unwrap();
    let http = Arc::new(Http(Mutex::new(vec![])));
    let adapter = Arc::new(
        ChatGptProvider::with_transport(
            ChatGptConfig { enabled: true, responses_url: native::RESPONSES_URL.into() },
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
        prepared: Arc::new(Mutex::new(std::collections::VecDeque::from([PreparedBinding {
            key,
            account: session.active().unwrap(),
            provider: adapter,
            fast: false,
            in_flight: 0,
        }]))),
    };
    for n in 0..2 {
        let mut request = wire.clone();
        if n == 1 {
            let bob = tokens("bob");
            let key = ChatGptSession::key(&bob);
            session.install(bob, true).await.unwrap();
            session.switch_account(&key).await.unwrap();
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
    assert_eq!(sent[0]["prompt_cache_key"], "s");
    let mut expected = sent[0].clone();
    expected["max_output_tokens"] = json!(1);
    assert_eq!(sent[1], expected);
    drop(sent);
    session.logout().await.unwrap();
    assert_eq!(session.current_account_id().as_deref(), Some("alice"));
    session.logout().await.unwrap();
    assert!(matches!(p.start(wire, CancellationToken::new()).await, Err(ProviderError::AuthRequired { .. })));
}
#[derive(Default)]
struct Memory(Mutex<Option<TokenSet>>, std::sync::atomic::AtomicUsize);
impl TokenKeyring for Memory {
    fn load(&self) -> Result<Option<TokenSet>, AuthError> {
        if self.1.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_ok() {
            return Err(AuthError::KeyringUnavailable);
        }
        Ok(self.0.lock().unwrap().clone())
    }
    fn store(&self, t: &TokenSet) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = Some(t.clone());
        self.1.store(0, Ordering::SeqCst);
        Ok(())
    }
    fn delete(&self) -> Result<(), AuthError> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}
#[derive(Default)]
struct MemoryVault {
    slots: Mutex<std::collections::BTreeMap<String, Arc<Memory>>>,
    index: Mutex<Option<AccountIndex>>,
}
impl MemoryVault {
    fn current(tokens: TokenSet) -> Arc<Self> {
        let vault = Arc::new(Self::default());
        vault.slot(CURRENT_SLOT).unwrap().store(&tokens).unwrap();
        vault
    }
    /// The next `reads` of this slot fail, until a new login is stored in it.
    fn fail_reads(&self, slot: &str, reads: usize) {
        self.slots.lock().unwrap().entry(slot.into()).or_default().1.store(reads, Ordering::SeqCst);
    }
}
impl AccountVault for MemoryVault {
    fn slot(&self, name: &str) -> Result<Arc<dyn TokenKeyring>, AuthError> {
        Ok(self.slots.lock().unwrap().entry(name.into()).or_default().clone())
    }
    fn load_index(&self) -> Result<Option<AccountIndex>, AuthError> {
        Ok(self.index.lock().unwrap().clone())
    }
    fn store_index(&self, index: &AccountIndex) -> Result<(), AuthError> {
        *self.index.lock().unwrap() = Some(index.clone());
        Ok(())
    }
}
fn tokens(account: &str) -> TokenSet {
    TokenSet {
        issuer: native::ISSUER.into(),
        account_id: account.into(),
        chatgpt_account_user_id: None,
        email: None,
        display_name: None,
        plan_type: None,
        workspace_id: None,
        workspace_name: None,
        access_token: "synthetic-access".into(),
        refresh_token: "synthetic-refresh".into(),
        expires_at_secs: auth::unix_now() + 3600,
    }
}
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
/// A vault with these accounts; the first is active and in the original slot.
async fn saved(names: &[&str]) -> Arc<MemoryVault> {
    let vault = Arc::new(MemoryVault::default());
    let s = ChatGptSession { storage: vault.clone(), ..Default::default() };
    for name in names {
        s.install(tokens(name), true).await.unwrap();
    }
    vault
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
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn prepared_request_cannot_be_sent_as_a_new_account_after_logout() {
    use harness_types::*;
    let s = Arc::new(ChatGptSession { storage: Arc::new(MemoryVault::default()), ..Default::default() });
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
    assert!(matches!(p.start(wire, CancellationToken::new()).await, Err(ProviderError::AuthRequired { .. })));
}
#[cfg(feature = "chatgpt-experimental")]
#[tokio::test]
async fn model_catalog_rejects_unadvertised_effort_before_network() {
    use harness_types::*;
    let s = Arc::new(ChatGptSession { storage: Arc::new(MemoryVault::default()), ..Default::default() });
    s.install_locked(tokens("alice")).await.unwrap();
    s.model_capabilities
        .lock()
        .unwrap()
        .insert("synthetic".into(), json!({"effort_levels":["low","medium"],"input_modalities":["text"]}));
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
    assert!(matches!(p.prepare(request.clone()), Err(ProviderError::CapabilityUnsupported { .. })));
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

#[tokio::test]
async fn refresh_usage_for_key_does_not_spin_when_throttled_without_inflight() {
    let session = ChatGptSession { storage: Arc::new(MemoryVault::default()), ..Default::default() };
    session.install(tokens("alice"), true).await.unwrap();
    let account = session.accounts.lock().unwrap().entries[0].clone();
    let key = account.record.key.clone();
    // Simulate a recent failed attempt inside the 60s throttle window with no in-flight refresh.
    account.usage_attempt.store(auth::unix_now(), Ordering::Release);
    account.usage_refresh_in_flight.store(false, Ordering::Release);
    timeout(Duration::from_millis(250), session.refresh_usage_for_key(&key))
        .await
        .expect("refresh_usage_for_key must return immediately instead of spinning forever");
}

#[cfg(feature = "chatgpt-experimental")]
mod image_generation {
    use super::*;
    use crate::{HttpRequestSpec, HttpSseResponse, HttpStatusFailure, HttpTransport, HttpTransportError};

    const EXHAUSTED: &str = r#"{"error":{"type":"usage_limit_reached","resets_in_seconds":7200}}"#;

    struct Once(Option<bytes::Bytes>);
    impl futures_core::Stream for Once {
        type Item = Result<bytes::Bytes, ProviderError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.0.take().map(Ok))
        }
    }
    /// Answers with the listed status for an account, otherwise with one image.
    #[derive(Default)]
    struct Images {
        sent: Mutex<Vec<(String, String, Value)>>,
        fail: Vec<(&'static str, u16, &'static str)>,
    }
    impl HttpTransport for Images {
        fn post_sse(
            &self,
            req: HttpRequestSpec,
            _: CancellationToken,
        ) -> BoxFuture<Result<HttpSseResponse, HttpTransportError>> {
            let id = req.headers.iter().find(|(k, _)| k == "chatgpt-account-id").unwrap().1.clone();
            let failure = self.fail.iter().find(|f| f.0 == id).map(|f| HttpStatusFailure {
                status: f.1,
                retry_after_ms: None,
                body: f.2.into(),
            });
            self.sent.lock().unwrap().push((id, req.url, req.body.json()));
            Box::pin(async move {
                match failure {
                    Some(failure) => Err(HttpTransportError::Status(failure)),
                    None => Ok(HttpSseResponse {
                        status: 200,
                        stream: Box::pin(Once(Some(r#"{"data":[{"b64_json":"aW1n"}],"size":"1024x1024"}"#.into()))),
                    }),
                }
            })
        }
    }
    impl Images {
        fn accounts(&self) -> Vec<String> {
            self.sent.lock().unwrap().iter().map(|s| s.0.clone()).collect()
        }
    }

    async fn fixture(fail: Vec<(&'static str, u16, &'static str)>) -> (ChatGptSession, Arc<Images>) {
        let http = Arc::new(Images { fail, ..Default::default() });
        let session = ChatGptSession {
            storage: Arc::new(MemoryVault::default()),
            transport: Some(http.clone()),
            ..Default::default()
        };
        session.install(tokens("alice"), true).await.unwrap();
        session.install(tokens("bob"), true).await.unwrap();
        (session, http)
    }
    fn request() -> ImageRequest {
        ImageRequest { prompt: "a fox".into(), references: vec![] }
    }
    async fn generate(s: &ChatGptSession) -> Result<GeneratedImage, ProviderError> {
        s.generate_image(&request(), &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn exhausted_image_quota_uses_the_next_account_and_leaves_chat_alone() {
        let (s, http) = fixture(vec![("alice", 429, EXHAUSTED)]).await;
        let active = s.current_account_key();
        let image = generate(&s).await.unwrap();
        assert_eq!(
            (image.bytes.as_slice(), image.size.as_deref(), image.accounts_tried),
            (b"img".as_slice(), Some("1024x1024"), 2)
        );
        // The exhausted account is not asked again before its reset.
        assert_eq!(generate(&s).await.unwrap().accounts_tried, 1);
        assert_eq!(http.accounts(), ["alice", "bob", "bob"]);
        assert_eq!(s.current_account_key(), active);
        assert!(s
            .accounts
            .lock()
            .unwrap()
            .entries
            .iter()
            .all(|a| a.record.cooldown.is_none() && a.eligible(quota_now_ms())));
    }

    #[tokio::test]
    async fn all_exhausted_reports_every_account_and_the_earliest_reset() {
        let (s, http) = fixture(vec![("alice", 429, EXHAUSTED), ("bob", 403, "{}")]).await;
        let Err(ProviderError::RateLimited { message, retry_after_ms: Some(wait) }) = generate(&s).await else {
            panic!("expected a quota error")
        };
        assert!(
            message.contains("account 1: no image quota until") && message.contains("account 2: HTTP 403"),
            "{message}"
        );
        assert!((7_100_000..=7_200_000).contains(&wait), "{wait}");
        assert_eq!(http.accounts().len(), 2);
    }

    #[tokio::test]
    async fn a_rejected_prompt_is_not_repeated_on_other_accounts() {
        let (s, http) =
            fixture(vec![("alice", 400, r#"{"error":{"code":"moderation_blocked","message":"secret detail"}}"#)]).await;
        let error = generate(&s).await.unwrap_err().to_string();
        assert!(error.contains("moderation_blocked") && !error.contains("secret"), "{error}");
        assert_eq!(http.accounts(), ["alice"]);
    }

    #[tokio::test]
    async fn paid_credits_and_manual_account_choice_are_respected() {
        let (s, http) = fixture(vec![]).await;
        {
            let accounts = s.accounts.lock().unwrap();
            let now = quota_now_ms();
            accounts.entries[0].quota.lock().unwrap().observe_usage(
                &json!({
                    "credits": {"has_credits": true},
                    "rate_limit": {"primary_window": {"used_percent": 100, "limit_window_seconds": 18000}},
                }),
                now,
            );
        }
        generate(&s).await.unwrap();
        assert_eq!(http.accounts(), ["bob"]);
        s.set_auto_rotate(false).await.unwrap();
        let error = generate(&s).await.unwrap_err().to_string();
        assert!(error.contains("spending credits is off") && error.contains("switching is off"), "{error}");
        assert_eq!(http.accounts().len(), 1);
    }

    #[tokio::test]
    async fn references_go_to_the_edit_endpoint() {
        let (s, http) = fixture(vec![]).await;
        let edit = ImageRequest { references: vec!["data:image/png;base64,AA==".into()], ..request() };
        s.generate_image(&edit, &CancellationToken::new()).await.unwrap();
        generate(&s).await.unwrap();
        let sent = http.sent.lock().unwrap();
        assert!(sent[0].1.ends_with("/images/edits") && sent[1].1.ends_with("/images/generations"));
        assert_eq!(sent[0].2["images"], json!([{"image_url": "data:image/png;base64,AA=="}]));
        assert_eq!((&sent[1].2["prompt"], sent[1].2.get("images")), (&json!("a fox"), None));
    }

    /// Spends image quota on the real subscription. Read-only: never refreshes or rewrites a stored login.
    /// IMAGE_PROBE_OUT=dir cargo test -p harness-providers --features chatgpt-experimental live_image -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "real subscription request"]
    async fn live_image_probe() {
        struct ReadOnly(Arc<dyn TokenKeyring>);
        impl TokenKeyring for ReadOnly {
            fn load(&self) -> Result<Option<TokenSet>, AuthError> {
                self.0.load()
            }
            fn store(&self, _: &TokenSet) -> Result<(), AuthError> {
                Err(AuthError::KeyringUnavailable)
            }
        }
        struct Vault;
        impl AccountVault for Vault {
            fn slot(&self, name: &str) -> Result<Arc<dyn TokenKeyring>, AuthError> {
                Ok(Arc::new(ReadOnly(OsAccountVault.slot(name)?)))
            }
            fn load_index(&self) -> Result<Option<AccountIndex>, AuthError> {
                OsAccountVault.load_index()
            }
            fn store_index(&self, _: &AccountIndex) -> Result<(), AuthError> {
                Err(AuthError::KeyringUnavailable)
            }
        }
        let out = std::path::PathBuf::from(std::env::var("IMAGE_PROBE_OUT").expect("IMAGE_PROBE_OUT"));
        // An unreachable issuer makes an expired login fail here instead of rotating the stored one.
        let s = ChatGptSession {
            storage: Arc::new(Vault),
            oauth: Arc::new(NativeOAuth::new("http://127.0.0.1:9")),
            ..Default::default()
        };
        let mut request = ImageRequest {
            prompt: "A lighthouse keeper's desk at dawn, warm painterly illustration, no text".into(),
            references: vec![],
        };
        let started = std::time::Instant::now();
        let first = s.generate_image(&request, &CancellationToken::new()).await.unwrap();
        eprintln!(
            "generate: {} bytes, size {:?}, accounts tried {}, {:?}",
            first.bytes.len(),
            first.size,
            first.accounts_tried,
            started.elapsed()
        );
        std::fs::write(out.join("probe-1.png"), &first.bytes).unwrap();
        use base64::Engine;
        request.references =
            vec![format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&first.bytes))];
        request.prompt = "Same picture, but it is night and the lamp on the desk is lit.".into();
        let started = std::time::Instant::now();
        let edit = s.generate_image(&request, &CancellationToken::new()).await.unwrap();
        eprintln!(
            "edit: {} bytes, size {:?}, accounts tried {}, {:?}",
            edit.bytes.len(),
            edit.size,
            edit.accounts_tried,
            started.elapsed()
        );
        std::fs::write(out.join("probe-2.png"), &edit.bytes).unwrap();
    }
}
