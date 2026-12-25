//! The squash a user asks for with session.compact.

use std::fs;
use std::sync::Arc;

use harness_context::SquashOutcome;
use harness_runtime::{
    reconstruct_session_context_from_events, ActorCompactRequest, ContextRevertMode, SessionActorConfig,
    SessionActorHandle, TurnRequest, WindowUsageSource,
};
use harness_types::events::{PinTargetKind, PreflightCompileStatus};
use harness_types::features::ContextLimits;
use harness_types::rpc::{CompactMode, RevertMode};
use harness_types::{HarnessFeatures, RejectionCode, RequestCapabilities, SessionId, WorkspaceId};
use tempfile::TempDir;

use crate::support::config::{one_provider_router, test_context_config};
use crate::support::files::{record_disk_and_store_write, with_workspace_actor};
use crate::support::open_store_with_session;
use crate::support::scripted::{usage_step, RecordingBackend, ScriptedToolRunner};

fn rejection(outcome: SquashOutcome) -> RejectionCode {
    match outcome {
        SquashOutcome::Rejected(rejection) => rejection.code,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn a_squash_needs_a_write_and_no_failed_check_since_its_basis() {
    with_workspace_actor(|actor| async move {
        let basis = actor.turn("Readonly exploration").await;
        assert_eq!(rejection(actor.squash(Some(&basis), false).await), RejectionCode::ReadonlyTxNoAutoSquash);

        // One turn writes and the next one only reads: together they are worth a squash.
        actor.change_file("src.rs", None, Some(b"fn ok() {}"));
        actor.turn("Write src.rs").await;
        actor.turn("Verify src.rs").await;
        assert!(matches!(actor.squash(Some(&basis), false).await, SquashOutcome::Executed { .. }));

        // A failed check stops even a squash the user insists on.
        let basis = actor.checkpoint().await;
        actor.next_turn_patches_a_file(PreflightCompileStatus::Failed);
        actor.turn("Break build").await;
        assert_eq!(rejection(actor.squash(Some(&basis), true).await), RejectionCode::PreflightFailedNoSquash);
    });
}

#[test]
fn a_squash_does_not_count_a_write_that_a_revert_took_back() {
    with_workspace_actor(|actor| async move {
        let (before, after) = (b"fn orig() {}".as_slice(), b"fn changed() {}".as_slice());
        actor.put_file("target.rs", before);
        let basis = actor.turn("Turn 0 baseline").await;
        actor.change_file("target.rs", Some(before), Some(after));
        actor.next_turn_patches_a_file(PreflightCompileStatus::Passed);
        actor.turn("Modify target.rs").await;
        assert_eq!(actor.file("target.rs").unwrap(), after);

        actor.revert(&basis, RevertMode::Both, ContextRevertMode::Truncate).await.unwrap();
        assert_eq!(actor.file("target.rs").unwrap(), before);

        actor.turn("Readonly probe after revert").await;
        for target in [None, Some(&basis)] {
            assert_eq!(rejection(actor.squash(target, false).await), RejectionCode::ReadonlyTxNoAutoSquash);
        }
    });
}

#[test]
fn a_squash_does_not_count_a_write_of_a_turn_that_a_context_revert_dropped() {
    with_workspace_actor(|actor| async move {
        let basis = actor.turn("Turn 0 baseline").await;
        actor.next_turn_patches_a_file(PreflightCompileStatus::Passed);
        actor.turn("Turn 1 writes").await;
        actor.revert(&basis, RevertMode::ContextOnly, ContextRevertMode::Truncate).await.unwrap();
        actor.turn("Turn 2 only reads").await;
        assert_eq!(rejection(actor.squash(Some(&basis), false).await), RejectionCode::ReadonlyTxNoAutoSquash);
    });
}

#[test]
fn a_squash_keeps_the_sealed_layer_and_the_prefix_of_its_epoch() {
    with_workspace_actor(|actor| async move {
        let baseline = actor.handle.submit_turn(TurnRequest::new("Pinned baseline")).await.unwrap();
        let snapshot = actor.handle.context_snapshot().await.unwrap();
        let basis = snapshot.active_checkpoint_id.clone().unwrap();
        let first_message = snapshot.window_messages[0].id.0.clone();
        actor.handle.toggle_pin(PinTargetKind::Message, first_message, true).await.unwrap();
        let before = actor.handle.context_snapshot().await.unwrap();

        actor.change_file("f.rs", None, Some(b"pub fn f() {}"));
        actor.turn("Modify f.rs").await;
        assert!(matches!(actor.squash(Some(&basis), true).await, SquashOutcome::Executed { .. }));

        let after = actor.handle.context_snapshot().await.unwrap();
        assert_eq!(after.epoch_no, before.epoch_no);
        assert_eq!(after.tower_state.sealed_layer3_text, before.tower_state.sealed_layer3_text);
        let reconstructed = reconstruct_session_context_from_events(&actor.store, &actor.session).unwrap();
        assert_eq!(reconstructed.tower_state, after.tower_state);

        let next = actor.handle.submit_turn(TurnRequest::new("Continue after the squash")).await.unwrap();
        assert!(baseline.prefix_blake3.is_some());
        assert_eq!(next.prefix_blake3, baseline.prefix_blake3);
    });
}

#[tokio::test]
async fn manual_squash_clears_canonical_usage_and_matches_restart() {
    let tmp = TempDir::new().unwrap();
    let ws_root = tmp.path().join("workspace");
    fs::create_dir_all(&ws_root).unwrap();
    let session_id = SessionId("sess-squash-usage-parity".to_string());
    let workspace_id = WorkspaceId("ws-squash-usage-parity".to_string());
    let store = open_store_with_session(tmp.path(), &ws_root, &session_id, &workspace_id);

    // Both turns report 30_000 input tokens: 10k new, 15k read from the cache, 5k written to it.
    let backend = Arc::new(RecordingBackend::new(
        RequestCapabilities::native_api(200_000),
        vec![usage_step("Turn 1 cached response"), usage_step("Turn 2 cached response")],
    ));
    let cfg = SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
        .with_store(Arc::clone(&store))
        .with_workspace(workspace_id.clone(), ws_root.clone())
        .with_context_config(test_context_config(100_000, ContextLimits::default()));
    let handle = SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    handle.submit_turn(TurnRequest::new("Turn 1 canonical usage")).await.unwrap();
    let snap_before = handle.context_snapshot().await.unwrap();
    assert_eq!(snap_before.window_usage_source, WindowUsageSource::ReportedCanonical);
    assert_eq!(snap_before.effective_window_tokens, 30_000);
    let cp1 = snap_before.active_checkpoint_id.clone().unwrap();

    // Without a write there would be nothing to squash.
    record_disk_and_store_write(
        &store,
        &workspace_id,
        &session_id,
        &ws_root,
        "usage.rs",
        "create",
        None,
        Some(b"fn usage() {}"),
        1,
        true,
    );
    handle.submit_turn(TurnRequest::new("Turn 2 with applied write")).await.unwrap();
    let snap_pre_squash = handle.context_snapshot().await.unwrap();
    assert_eq!(
        snap_pre_squash.window_usage_source,
        WindowUsageSource::ReportedCanonical,
        "precondition: the live actor still holds the canonical usage before the squash"
    );
    assert_eq!(snap_pre_squash.effective_window_tokens, 30_000);

    let compact = handle
        .compact(ActorCompactRequest {
            mode: CompactMode::RewindSquash,
            target_checkpoint_id: Some(cp1),
            explicit_squash_requested: true,
        })
        .await
        .unwrap();
    assert!(
        matches!(compact.squash_outcome, Some(SquashOutcome::Executed { .. })),
        "manual squash must execute, got {:?}",
        compact.squash_outcome
    );

    let online = handle.context_snapshot().await.unwrap();
    assert!(
        online.last_canonical_input_usage.is_none(),
        "post-squash the stale canonical usage must be cleared online"
    );
    assert_eq!(online.window_usage_source, WindowUsageSource::LocalEstimated);
    handle.shutdown().await.unwrap();

    // A restart must come to the same numbers as the running actor.
    let reconstructed = reconstruct_session_context_from_events(&store, &session_id).unwrap();
    assert!(reconstructed.last_canonical_input_usage.is_none());

    let cfg2 =
        SessionActorConfig::new(session_id.clone(), HarnessFeatures::default(), one_provider_router(&session_id))
            .with_store(Arc::clone(&store))
            .with_workspace(workspace_id, ws_root)
            .with_context_config(test_context_config(100_000, ContextLimits::default()))
            .with_reconstructed_context(reconstructed);
    let handle2 = SessionActorHandle::spawn(
        cfg2,
        Arc::new(RecordingBackend::new(RequestCapabilities::native_api(200_000), vec![])),
        Arc::new(ScriptedToolRunner::new(vec![])),
    )
    .unwrap();
    let restarted = handle2.context_snapshot().await.unwrap();
    assert_eq!(restarted.last_canonical_input_usage, online.last_canonical_input_usage);
    assert_eq!(restarted.window_usage_source, online.window_usage_source);
    assert_eq!(restarted.effective_window_tokens, online.effective_window_tokens);
    handle2.shutdown().await.unwrap();
}
