//! Model, thinking and tier of a session: what is saved, and who wins when a default changes.

use super::test_support::{command, Fixture};
use super::*;

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_and_thinking_persist_validate_and_restore() {
    let f = Fixture::new();
    let sid = f.create();
    let seq = f.seq(&sid);
    let bad = f
        .service
        .session_update(
            &f.admin,
            command(
                "bad-model",
                json!({"session_id":sid,
        "expected_seq":seq, "patch":{"explicit_model":"not-enabled"}}),
            ),
        )
        .await;
    assert!(bad.is_err());
    assert_eq!(f.seq(&sid), seq);
    f.service
        .session_update(
            &f.admin,
            command(
                "selection",
                json!({"session_id":sid,
        "expected_seq":seq, "patch":{"explicit_model":"test/two", "thinking":"high"}}),
            ),
        )
        .await
        .unwrap();
    let restored = f.restart();
    restored.ensure_session(&sid).unwrap().submit_turn(TurnRequest::new("restored")).await.unwrap();
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::High);
    drop(requests);
    let created = f
        .service
        .session_create(
            &f.admin,
            command(
                "explicit-create",
                json!({
        "workspace_id":"another", "explicit_model":"test/two", "thinking":"low"}),
            ),
        )
        .unwrap();
    let sid2 = created["session_id"].as_str().unwrap();
    f.restart().ensure_session(sid2).unwrap().submit_turn(TurnRequest::new("restored creation")).await.unwrap();
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::Low);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier_set_on_other_tier_keeps_session_explicit_selection() {
    let f = Fixture::new();
    let sid = f.create();
    let seq = f.seq(&sid);
    f.service
        .session_update(
            &f.admin,
            command(
                "sel",
                json!({"session_id":sid, "expected_seq":seq,
                    "patch":{"explicit_model":"test/two", "thinking":"high"}}),
            ),
        )
        .await
        .unwrap();
    let handle = f.service.ensure_session(&sid).unwrap();
    // 改绑无关的 low 档 / rebind the unrelated low tier
    f.service
        .tier_set(
            &f.admin,
            command(
                "rebind-low",
                json!({"scope":"machine", "tier":"low",
                    "primary":{"provider_id":"test","model_id":"one","default_thinking":"low"}}),
            ),
        )
        .await
        .unwrap();
    f.service.ensure_session(&sid).unwrap().submit_turn(TurnRequest::new("after rebind")).await.unwrap();
    drop(handle);
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::High);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn updating_a_session_whose_actor_ended_applies_the_settings() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.ensure_session(&sid).unwrap().shutdown().await.unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "closed-actor",
                json!({"session_id":sid,
        "expected_seq":f.seq(&sid), "patch":{"explicit_model":"test/two", "thinking":"high"}}),
            ),
        )
        .await
        .unwrap();
    f.service.ensure_session(&sid).unwrap().submit_turn(TurnRequest::new("recovered")).await.unwrap();
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.last().unwrap().model_id, "two");
    assert_eq!(requests.last().unwrap().thinking, ThinkingLevel::High);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn tier_update_preserves_explicit_model_and_synchronizes_idle_active_tier() {
    let f = Fixture::new();
    let sid = f.create();
    for (id, patch) in
        [("select", json!({"explicit_model":"test/two","thinking":"high"})), ("tier", json!({"baseline_tier":"low"}))]
    {
        f.service
            .session_update(&f.admin, command(id, json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":patch})))
            .await
            .unwrap();
    }
    let values: (String, String, String, String) = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT baseline_tier,active_tier,model_id,settings_json FROM session WHERE id=?1",
                [&sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .unwrap();
    assert_eq!((&values.0, &values.1, &values.2), (&"low".into(), &"low".into(), &"two".into()));
    assert_eq!(serde_json::from_str::<Value>(&values.3).unwrap()["explicit_model"], "test/two");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_feature_change_reaches_existing_sessions_that_did_not_override_it() {
    let f = Fixture::new();
    let new = |id: &str| {
        f.service.session_create(&f.admin, command(id, json!({"workspace_id":"isolated"}))).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (plain, own, idle) = (new("plain"), new("own-session"), new("idle"));
    for sid in [&plain, &own] {
        f.service.ensure_session(sid).unwrap();
    }
    let set = |id: &str, body: Value| command(id, body);
    f.service
        .features_set(&f.admin, set("own", json!({"scope":"session","id":own,"patch":{"image_ttl_turns":9}})))
        .await
        .unwrap();
    f.service.features_set(&f.admin, set("machine", json!({"scope":"machine","patch":{
        "image_ttl_turns":5, "enable_subagents":false, "enable_browser":false, "enable_turn_quota":false, "handoff_force_percent":80
    }}))).await.unwrap();
    for (sid, ttl) in [(&plain, 5), (&own, 9), (&idle, 5)] {
        let stored = f.service.load_features("session", sid).unwrap();
        assert_eq!(
            (stored.image_ttl_turns, stored.enable_subagents, stored.handoff_force_percent),
            (ttl, false, Some(80))
        );
        // 浏览器在建会话时固定；回合额度实时读机器级 / Fixed at creation; read live from the machine.
        assert!(stored.enable_browser && stored.enable_turn_quota);
        if sid != &idle {
            let live = f.service.sessions.lock().unwrap()[sid.as_str()].features.lock().unwrap().clone();
            assert_eq!(live, stored);
        }
    }
}
