//! A model that loses its cache on a thinking switch is remembered for every session of the store.

use std::sync::Arc;

use harness_runtime::{
    load_downgrades, ManualClock, RoutingMode, SessionActorHandle, TurnRequest,
    CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE, CAPABILITY_TABLE_VERSION,
};
use harness_store::{meta, Store};
use harness_types::events::RunStatus;
use harness_types::live::EphemeralNotification;
use harness_types::{ModelSelector, OverrideDuration, SessionId, ThinkingLevel, WorkspaceId};

use crate::cache_guard::lossless_backend_with_opus_baseline;
use crate::fake::{FakeStepScript, FakeToolRunner};
use crate::support;

const NOW: i64 = 1_700_000_000_000;

fn store() -> Arc<Store> {
    support::temp_store(&WorkspaceId::new("workspace"))
}

/// A new session in `store` whose first reply warms the cache and whose second one has lost most of it.
fn session_in(store: &Arc<Store>, name: &str) -> SessionActorHandle {
    let session = SessionId(name.into());
    support::add_session(store, &session, &WorkspaceId::new("workspace"));
    let (backend, mut cfg) = lossless_backend_with_opus_baseline();
    backend.push_scripts([
        FakeStepScript::text_with_cache_read("warm", 10_000),
        FakeStepScript::text_with_cache_read("dropped", 4_000),
        FakeStepScript::text("spare reply"),
        FakeStepScript::text("spare reply"),
    ]);
    cfg.session_id = session.clone();
    cfg.router_config.session_id = session;
    let cfg = cfg.with_store(Arc::clone(store)).with_clock(Arc::new(ManualClock::new(NOW)));
    SessionActorHandle::spawn(cfg, backend, Arc::new(FakeToolRunner::new())).expect("spawn")
}

fn thinking_switch() -> TurnRequest {
    TurnRequest::new("switch").with_override(ModelSelector {
        tier: None,
        explicit_model: None,
        thinking: Some(ThinkingLevel::XHigh),
        duration: OverrideDuration::Turn,
    })
}

async fn route_of_a_new_session(store: &Arc<Store>, name: &str) -> RoutingMode {
    let session = session_in(store, name);
    let outcome = session.submit_turn(thinking_switch()).await.expect("turn with a thinking switch");
    session.shutdown().await.expect("close the session");
    outcome.override_outcomes[0].routing_mode
}

fn stored_downgrades(store: &Store) -> usize {
    load_downgrades(store, CAPABILITY_TABLE_VERSION, NOW).expect("read the downgrades").len()
}

#[tokio::test]
async fn a_downgrade_reaches_every_session_that_starts_after_it() {
    let store = store();
    let first = session_in(&store, "first");
    let second = session_in(&store, "second");
    first.submit_turn(TurnRequest::new("warm")).await.expect("warm the first session");
    second.submit_turn(TurnRequest::new("warm")).await.expect("warm the second session");
    assert_eq!(route_of_a_new_session(&store, "before").await, RoutingMode::InPlace);

    assert_eq!(first.submit_turn(thinking_switch()).await.expect("first drop").cache_downgrades.len(), 1);
    assert_eq!(route_of_a_new_session(&store, "after").await, RoutingMode::ShadowConsultAndInject);

    // The second session started before that and finds the same drop by itself. The list keeps one entry.
    assert_eq!(second.submit_turn(thinking_switch()).await.expect("second drop").cache_downgrades.len(), 1);
    assert_eq!(stored_downgrades(&store), 1);
    first.shutdown().await.expect("close the first session");
    second.shutdown().await.expect("close the second session");
}

#[tokio::test]
async fn an_unreadable_list_counts_as_empty_and_the_next_downgrade_replaces_it() {
    let store = store();
    store
        .write_with(|tx, _| meta::set_raw(tx, "capability_downgrades", r#"{"not":"a list"}"#))
        .expect("store a row of another shape");
    let session = session_in(&store, "first");
    session.submit_turn(TurnRequest::new("warm")).await.expect("warm the session");

    let switched = session.submit_turn(thinking_switch()).await.expect("switch");
    assert_eq!(switched.override_outcomes[0].routing_mode, RoutingMode::InPlace);
    assert_eq!(switched.cache_downgrades.len(), 1);
    assert_eq!(stored_downgrades(&store), 1);
    session.shutdown().await.expect("close the session");
}

#[tokio::test]
async fn a_downgrade_that_cannot_be_stored_warns_and_still_applies_to_its_session() {
    let store = store();
    // The writer runs without triggers, so a unique index and a row that occupies it refuse the list.
    store
        .write_with(|tx, _| {
            tx.execute_batch(
                "CREATE UNIQUE INDEX one_capability_row ON meta(substr(key, 1, 10)) WHERE key LIKE 'capability%';
                 INSERT INTO meta(key, value_json) VALUES ('capability blocker', '0')",
            )?;
            Ok(())
        })
        .expect("block the row");
    let session = session_in(&store, "first");
    session.submit_turn(TurnRequest::new("warm")).await.expect("warm the session");

    let dropped = session.submit_turn(thinking_switch()).await.expect("a failed save does not fail the turn");
    assert_eq!(dropped.status, RunStatus::Succeeded);
    assert_eq!(dropped.cache_downgrades.len(), 1);
    let has_warning = dropped.warnings.iter().any(|warning| {
        matches!(warning, EphemeralNotification::ServerWarning { code, .. }
            if code == CAPABILITY_DOWNGRADE_PERSIST_FAILED_WARNING_CODE)
    });
    assert!(has_warning, "{:?}", dropped.warnings);
    assert_eq!(stored_downgrades(&store), 0);

    let next = session.submit_turn(thinking_switch()).await.expect("next switch");
    assert_eq!(next.override_outcomes[0].routing_mode, RoutingMode::ShadowConsultAndInject);
    session.shutdown().await.expect("close the session");
}
