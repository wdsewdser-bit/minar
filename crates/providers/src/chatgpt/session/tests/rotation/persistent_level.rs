//! The Persistent level: one account, one native run, and the handoff to a fresh one.

use super::*;
use crate::chatgpt::persistent::{Policy, MODEL};

use harness_types::{Block, Message, NativeItem, Provenance, Role};

fn msg(role: Role, blocks: Vec<Block>, native_items: Vec<NativeItem>) -> Message {
    Message {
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
    }
}

fn persistent_request() -> PreparedRequest {
    use harness_types::*;
    PreparedRequest { model_id: MODEL.into(), tier: Tier::XHigh, thinking: ThinkingLevel::Persistent, ..request() }
}

/// Alice may start Persistent runs.
fn allow_alice(s: &ChatGptSession) {
    let policy = Policy { budget_seconds: 86_400, refresh_seconds: Some(43_200) };
    s.model_capabilities.lock().unwrap().insert(MODEL.into(), json!({"effort_levels":["low","max"]}));
    *s.persistent_policy.lock().unwrap() = Some((ChatGptSession::key(&tokens("alice")), policy));
}

#[tokio::test]
async fn only_the_root_sets_a_persistent_budget() {
    let (s, _) = fixture(vec![]).await;
    let p = s.provider(None);
    let table = crate::CapabilityTable::shared();
    let key = ChatGptSession::key(&tokens("alice"));
    let mut child = persistent_request();
    child.run_id = "child".into();
    assert!(p.prepare_persistent_child(child.clone(), table, &key).is_err());
    allow_alice(&s);
    assert!(p.prepare_persistent_child(child.clone(), table, "other").is_err());
    let fresh = p.prepare_persistent_child(child.clone(), table, &key).unwrap();
    assert!(persistent::is_wire(&fresh.payload));
    assert!(!fresh.payload.to_string().contains("task deadline"));
    let root = persistent_request();
    let wire = p.prepare(root.clone()).unwrap();
    let deadline = s.persistent_fork_deadline(root.run_id.as_str()).unwrap();
    assert!(wire.payload.to_string().contains(&deadline));
    child.messages.push(msg(Role::User, vec![Block::Text { text: deadline.clone() }], vec![]));
    let fork = p.prepare_persistent_child(child, table, &key).unwrap();
    assert_eq!(fork.payload.to_string().matches(&deadline).count(), 1);
    assert!(!s.is_persistent_run("child"));
}

#[tokio::test]
async fn persistent_is_native_and_does_not_rotate_or_replace_max() {
    use harness_types::*;
    let (s, http) = fixture(vec!["alice"]).await;
    let p = s.provider(None);
    let mut request = persistent_request();
    assert!(p.prepare(request.clone()).is_err());
    assert!(http.sent.lock().unwrap().is_empty());
    allow_alice(&s);
    assert_eq!(s.thinking_capabilities()[MODEL]["native_persistent"], true);
    assert_eq!(s.thinking_capabilities()[MODEL]["native_persistent_tier"], true);
    let first = p.prepare(request.clone()).unwrap();
    assert_eq!(first.payload["reasoning"], json!({"effort":"disabled","context":"all_turns","summary":"auto"}));
    assert_eq!(first.payload["stream_options"], json!({"reasoning_summary_delivery":"sequential_cutoff"}));
    request.step_id = "two".into();
    let followup = p.prepare(request.clone()).unwrap();
    assert_eq!(first.payload["input"][0], followup.payload["input"][0]);
    // Step 2 appends reasoning/tool history; everything before the trailing deadline must be a byte-stable prefix.
    let mut later = request.clone();
    later.step_id = "three".into();

    request.messages = vec![msg(Role::User, vec![Block::Text { text: "hi".into() }], vec![])];
    later.messages = vec![
        request.messages[0].clone(),
        msg(
            Role::Assistant,
            vec![Block::ToolUse {
                call_id: "c1".into(),
                name: "run_code".into(),
                input: json!({"code": "a"}),
                rationale: None,
            }],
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
    let (a, b) = (p.prepare(request.clone()).unwrap(), p.prepare(later.clone()).unwrap());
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
    later.thinking = ThinkingLevel::Max;
    later.tools_schema = json!([{"name": "run_code", "description": "Runs it.", "parameters": {}}]);
    let normal = p.prepare(later).unwrap().payload;
    assert_eq!(normal["tools"][0]["type"], "custom", "outside of Persistent a program is plain text");
    let [.., call, result] = &normal["input"].as_array().unwrap()[..] else { panic!("{normal}") };
    assert_eq!((&call["type"], &call["input"]), (&json!("custom_tool_call"), &json!("a")));
    assert_eq!((&result["type"], &result["output"]), (&json!("custom_tool_call_output"), &json!("saved")));
    request.thinking = ThinkingLevel::Persistent;
    request.model_id = "gpt-6.2-astra".into();
    assert!(p.prepare(request).is_err());
}

#[tokio::test]
async fn persistent_request_stops_before_sending_once_the_window_is_full() {
    let (s, http) = fixture(vec!["alice"]).await;
    let p = s.provider(None);
    allow_alice(&s);
    let wire = p.prepare(persistent_request()).unwrap();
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
async fn a_persistent_run_on_credits_ends_when_they_are_refused() {
    let (s, http) = fixture(vec!["alice"]).await;
    allow_alice(&s);
    s.set_credits_fallback(true);
    let alice = s.accounts.lock().unwrap().entries[0].clone();
    let usage = json!({"rate_limit":{"primary_window":{"used_percent":100}},"credits":{"has_credits":true}});
    alice.quota.lock().unwrap().observe_usage(&usage, quota_now_ms());
    assert!(alice.credits_ok(quota_now_ms()));
    let p = s.provider(None);
    let wire = p.prepare(persistent_request()).unwrap();
    assert!(matches!(p.start(wire, CancellationToken::new()).await, Err(ProviderError::RateLimited { .. })));
    assert_eq!(*http.sent.lock().unwrap(), ["alice"], "the run does not move to bob");
    assert!(!alice.credits_ok(quota_now_ms()));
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
            std::future::poll_fn(|cx| std::task::Poll::Ready(std::future::Future::poll(pending.as_mut(), cx))).await,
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
