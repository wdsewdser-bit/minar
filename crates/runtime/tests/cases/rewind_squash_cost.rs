//! Synthetic input-cost comparisons plus the durable rewind closure contract.
//! No live providers, personal transcripts, or production cost policy changes.

use super::{
    init_store_and_session, record_disk_and_store_write, test_context_config, test_router_config,
    RecordingBackend, ScriptedStep, ScriptedToolRunner,
};
use harness_context::SquashOutcome;
use harness_runtime::{
    evaluate_idle_squash_policy, reconstruct_session_context_from_events,
    rewind::sealed_checkpoint_native_ref, ActorCompactRequest, IdleSquashContext, RoutingMode,
    SessionActorConfig, SessionActorHandle, SquashDecision, SquashSkipReason, TurnRequest,
};
use harness_types::{
    events::{Block, PersistentEvent, PreflightCompileStatus, RunStatus},
    features::ContextLimits,
    rpc::CompactMode,
    EphemeralNotification, HarnessFeatures, ModelEvent, ModelSelector, OverrideDuration,
    RequestCapabilities, SessionId, ThinkingLevel, TokenUsage, WorkspaceId,
};
use std::{fs, sync::Arc};
use tempfile::TempDir;

#[derive(Clone, Copy)]
struct Counters {
    uncached: u64,
    read: u64,
    write_5m: u64,
    write_1h: u64,
}

// Hypothetical subscription-route weights, NOT prices or billing records.
// Costs are in hundredths of one ordinary input token.
const WEIGHTS: [u64; 4] = [100, 10, 125, 125];
const HORIZONS: [usize; 3] = [1, 3, 5];

impl Counters {
    fn cost(self) -> i128 {
        [self.uncached, self.read, self.write_5m, self.write_1h]
            .into_iter()
            .zip(WEIGHTS)
            .map(|(count, weight)| i128::from(count) * i128::from(weight))
            .sum()
    }
}

fn estimate(trace: &[Option<Counters>], count: usize) -> Option<i128> {
    trace
        .get(..count)?
        .iter()
        .map(|step| Some(step.as_ref()?.cost()))
        .sum()
}

fn replay(
    warm_prefix: u64,
    compacted_prefix: u64,
    reused_first: u64,
) -> [[Option<Counters>; 5]; 2] {
    assert!(reused_first <= compacted_prefix && compacted_prefix <= warm_prefix);
    // Equal fresh input on both arms; model behavior/output is held fixed, not tested.
    let replay_arm = |prefix, first_read| {
        let mut read = first_read;
        let mut prior = prefix;
        [2_000, 3_000, 1_500, 2_000, 3_000].map(|fresh| {
            let next = Counters {
                uncached: 0,
                read,
                write_5m: 0,
                write_1h: prior + fresh - read,
            };
            prior += fresh;
            read = prior;
            Some(next)
        })
    };
    [
        replay_arm(warm_prefix, warm_prefix),
        replay_arm(compacted_prefix, reused_first),
    ]
}

fn deltas(arms: &[[Option<Counters>; 5]; 2]) -> [Option<i128>; 3] {
    HORIZONS.map(|count| Some(estimate(&arms[1], count)? - estimate(&arms[0], count)?))
}

#[test]
fn shallow_fold_reduces_input_but_costs_more_at_every_short_horizon() {
    let arms = replay(120_000, 115_000, 97_500);
    assert_eq!(
        deltas(&arms),
        [Some(1_962_500), Some(1_862_500), Some(1_762_500)]
    );
}

#[test]
fn deep_fold_can_win_after_an_expensive_cold_first_request() {
    let arms = replay(224_000, 29_000, 0);
    assert_eq!(
        deltas(&arms),
        [Some(1_385_000), Some(-2_515_000), Some(-6_415_000)]
    );
}

#[test]
fn missing_write_usage_or_a_short_trace_is_not_zero_cost() {
    let mut arms = replay(224_000, 29_000, 0);
    arms[1][2] = None;
    assert_eq!(deltas(&arms), [Some(1_385_000), None, None]);
    assert_eq!(estimate(&arms[0][..4], 5), None);
}

#[test]
fn replay_does_not_change_hard_policy_or_override_explicit_requests() {
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let mut ctx = IdleSquashContext {
        features: HarnessFeatures {
            enable_rewind_squash: true,
            enable_silent_preflight: true,
            ..HarnessFeatures::default()
        },
        capabilities: caps,
        has_tx_start_checkpoint: true,
        applied_file_changes: 1,
        explicit_squash_requested: false,
        preflight_status: Some(PreflightCompileStatus::Passed),
    };
    // Today this profitable-to-defer small fold is still eligible; the replay
    // describes the economics without mutating Actor policy.
    assert!(deltas(&replay(120_000, 115_000, 97_500))[2].unwrap() > 0);
    assert!(evaluate_idle_squash_policy(&ctx).should_squash());

    // Even a theoretically profitable immediate fold cannot bypass real guards.
    assert!(deltas(&replay(224_000, 29_000, 0))[2].unwrap() < 0);
    ctx.explicit_squash_requested = true;
    ctx.preflight_status = Some(PreflightCompileStatus::Failed);
    assert!(matches!(
        evaluate_idle_squash_policy(&ctx),
        SquashDecision::Skip {
            reason: SquashSkipReason::PreflightFailedNoSquash,
            keep_hot_cache: true,
            ..
        }
    ));
    ctx.preflight_status = Some(PreflightCompileStatus::Passed);
    ctx.has_tx_start_checkpoint = false;
    assert!(matches!(
        evaluate_idle_squash_policy(&ctx),
        SquashDecision::Skip {
            reason: SquashSkipReason::NoTxStartCheckpoint,
            keep_hot_cache: true,
            ..
        }
    ));
    ctx.has_tx_start_checkpoint = true;
    ctx.capabilities.rewind_available = false;
    assert!(matches!(
        evaluate_idle_squash_policy(&ctx),
        SquashDecision::Skip {
            reason: SquashSkipReason::BackendUnsupported,
            keep_hot_cache: true,
            ..
        }
    ));

    ctx.capabilities.rewind_available = true;
    ctx.applied_file_changes = 0;
    ctx.explicit_squash_requested = false;
    assert!(matches!(
        evaluate_idle_squash_policy(&ctx),
        SquashDecision::Skip {
            reason: SquashSkipReason::ReadonlyTxNoAutoSquash,
            keep_hot_cache: true,
            ..
        }
    ));
    ctx.explicit_squash_requested = true;
    assert!(evaluate_idle_squash_policy(&ctx).should_squash());
}

#[tokio::test]
async fn a_persist_failure_preserves_writes_and_both_distinct_summaries_after_retry() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("cache-squash-closure");
    let wid = WorkspaceId::new("cache-squash-workspace");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    let mut caps = RequestCapabilities::claude_subscription();
    caps.rewind_available = true;
    let reply = |text: &str| ScriptedStep {
        events: vec![
            ModelEvent::TextDelta {
                text: text.to_owned(),
            },
            ModelEvent::Finished {
                finish_reason: "stop".into(),
                native_finish_reason: None,
            },
        ],
    };
    let backend = Arc::new(RecordingBackend::new(
        caps,
        vec![
            reply("synthetic baseline"),
            reply(concat!(
                "Close the first write. ",
                "<note kind=\"progress\" task=\"same-task\" status=\"active\">",
                "first-state-needs-review</note>"
            )),
            reply(concat!(
                "Close the second write. ",
                "<note kind=\"progress\" task=\"same-task\" status=\"active\">",
                "second-state-needs-verification</note>"
            )),
        ],
    ));
    let anchor_key = format!("backend_anchor:{sid}:{sid}-run-1");
    store
        .write_with(move |db, _| {
            db.execute(
            "INSERT INTO meta(key,value_json) VALUES (?1, '{\"anchor\":\"first-native-anchor\"}')",
            [anchor_key],
        )?;
            Ok(())
        })
        .unwrap();
    let cfg = SessionActorConfig::new(
        sid.clone(),
        HarnessFeatures::default(),
        test_router_config(&sid),
    )
    .with_store(store.clone())
    .with_workspace(wid.clone(), root.clone())
    .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let actor =
        SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();
    let target = |checkpoint| ActorCompactRequest {
        mode: CompactMode::RewindSquash,
        target_checkpoint_id: Some(checkpoint),
        explicit_squash_requested: true,
    };
    actor
        .submit_turn(TurnRequest::new("Synthetic baseline"))
        .await
        .unwrap();
    let seed = actor
        .context_snapshot()
        .await
        .unwrap()
        .active_checkpoint_id
        .unwrap();
    let basis = sealed_checkpoint_native_ref(&store, sid.as_str(), seed.as_str()).unwrap();
    assert_eq!(basis.0, "first-native-anchor");

    record_disk_and_store_write(
        &store,
        &wid,
        &sid,
        &root,
        "fixture.txt",
        "create",
        None,
        Some(b"state A"),
        1,
        true,
    );
    actor
        .submit_turn(TurnRequest::new("Work item A"))
        .await
        .unwrap();
    let out = actor.compact(target(seed)).await.unwrap();
    assert!(matches!(
        out.squash_outcome,
        Some(SquashOutcome::Executed { .. })
    ));
    let first = actor
        .context_snapshot()
        .await
        .unwrap()
        .active_checkpoint_id
        .unwrap();
    record_disk_and_store_write(
        &store,
        &wid,
        &sid,
        &root,
        "fixture.txt",
        "replace",
        Some(b"state A"),
        Some(b"state B"),
        2,
        true,
    );
    actor
        .submit_turn(TurnRequest::new("Work item B"))
        .await
        .unwrap();

    let before = reconstruct_session_context_from_events(&store, &sid).unwrap();
    let active_before = actor.context_snapshot().await.unwrap().active_checkpoint_id;
    // Fail after the prospective summary insert, before context and checkpoint are committed.
    store
        .write_with(|db, _| {
            db.execute_batch(
                "CREATE TRIGGER fail_squash_fixture BEFORE INSERT ON event
            WHEN new.type='context.activated'
                 AND json_extract(new.payload_json,'$.reason')='rewind_squash'
            BEGIN SELECT RAISE(ABORT,'synthetic squash persist failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    let error = actor.compact(target(first.clone())).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("synthetic squash persist failure"),
        "{error}"
    );
    assert_eq!(
        actor.context_snapshot().await.unwrap().active_checkpoint_id,
        active_before
    );
    assert_eq!(
        reconstruct_session_context_from_events(&store, &sid).unwrap(),
        before
    );
    assert_eq!(fs::read(root.join("fixture.txt")).unwrap(), b"state B");

    store
        .write_with(|db, _| {
            db.execute_batch("DROP TRIGGER fail_squash_fixture")?;
            Ok(())
        })
        .unwrap();
    let retry = actor.compact(target(first)).await.unwrap();
    assert!(matches!(
        retry.squash_outcome,
        Some(SquashOutcome::Executed { .. })
    ));
    let live = actor.context_snapshot().await.unwrap();
    actor.shutdown().await.unwrap();
    let durable = reconstruct_session_context_from_events(&store, &sid).unwrap();
    assert_eq!(durable.tower_state.epoch_no, before.tower_state.epoch_no);
    assert_eq!(durable.window_messages, live.window_messages);
    assert_eq!(durable.active_checkpoint_id, live.active_checkpoint_id);
    assert_eq!(
        sealed_checkpoint_native_ref(
            &store,
            sid.as_str(),
            durable.active_checkpoint_id.as_ref().unwrap().as_str()
        ),
        Some(basis.clone())
    );

    let summaries: Vec<_> = durable
        .window_messages
        .iter()
        .flat_map(|message| {
            message.blocks.iter().filter_map(|block| match block {
                Block::SystemSquash { summary, .. } => Some((message.seq, summary.as_str())),
                _ => None,
            })
        })
        .collect();
    assert_eq!(
        summaries.len(),
        2,
        "the failed attempt must not produce a third summary"
    );
    assert!(
        summaries.iter().all(|(seq, _)| *seq > basis.1),
        "neither summary is in the original native prefix"
    );
    assert!(summaries[0].1.contains("first-state-needs-review"));
    assert!(summaries[1].1.contains("second-state-needs-verification"));
    assert_eq!(fs::read(root.join("fixture.txt")).unwrap(), b"state B");
    let applied: u64 = store
        .read_with(|db| {
            Ok(db.query_row(
                "SELECT COUNT(*) FROM file_change WHERE phase='applied'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(applied, 2);
    store.shutdown().unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FoldResult {
    NoNativeAnchor,
    PersistFailed,
    Activated,
}

async fn run_deferred_guard(result: FoldResult) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    fs::create_dir_all(&root).unwrap();
    let sid = SessionId::new("cache-squash-deferred");
    let wid = WorkspaceId::new("cache-squash-deferred-ws");
    let store = init_store_and_session(tmp.path(), &root, &sid, &wid);
    if result != FoldResult::NoNativeAnchor {
        let key = format!("backend_anchor:{sid}:{sid}-run-1");
        store
            .write_with(move |db, _| {
                db.execute(
                    "INSERT INTO meta(key,value_json) VALUES (?1, '{\"anchor\":\"safe-fixture\"}')",
                    [key],
                )?;
                Ok(())
            })
            .unwrap();
    }
    let caps = RequestCapabilities {
        lossless_thinking_switch: true,
        ..RequestCapabilities::claude_subscription()
    };
    let step = |label: &str, sample: Option<(u64, u64)>| {
        let mut events = vec![ModelEvent::TextDelta {
            text: label.to_owned(),
        }];
        if let Some((read, reasoning)) = sample {
            events.push(ModelEvent::Usage {
                usage: TokenUsage {
                    input_tokens: 200,
                    output_tokens: 5_000,
                    cache_read_tokens: read,
                    reasoning_tokens: Some(reasoning),
                    ..TokenUsage::default()
                },
            });
        }
        events.push(ModelEvent::Finished {
            finish_reason: "stop".into(),
            native_finish_reason: None,
        });
        ScriptedStep { events }
    };
    let backend = Arc::new(RecordingBackend::new(
        caps,
        vec![
            step(
                "warm + enough exploration to seal a transaction basis",
                Some((10_000, 3_000)),
            ),
            step("closing turn has no reported usage yet", None),
            step("first post-boundary cache observation", Some((4_000, 0))),
        ],
    ));
    let cfg = SessionActorConfig::new(
        sid.clone(),
        HarnessFeatures::default(),
        test_router_config(&sid),
    )
    .with_store(store.clone())
    .with_workspace(wid, root)
    .with_context_config(test_context_config(200_000, ContextLimits::default()));
    let actor =
        SessionActorHandle::spawn(cfg, backend, Arc::new(ScriptedToolRunner::new(vec![]))).unwrap();

    let warm = actor
        .submit_turn(TurnRequest::new("Seed warm prefix"))
        .await
        .unwrap();
    assert_eq!(warm.status, RunStatus::Succeeded);
    assert!(actor
        .context_snapshot()
        .await
        .unwrap()
        .tx_start_checkpoint_id
        .is_some());
    let change = actor
        .set_effort(ModelSelector {
            tier: None,
            explicit_model: None,
            thinking: Some(ThinkingLevel::High),
            duration: OverrideDuration::Pinned,
        })
        .await
        .unwrap();
    assert_eq!(change.routing_mode, RoutingMode::InPlace);
    assert!(!change.requires_skeletal_handoff);

    if result == FoldResult::PersistFailed {
        store
            .write_with(|db, _| {
                db.execute_batch(
                    "CREATE TRIGGER fail_deferred_squash BEFORE INSERT ON event
                WHEN new.type='context.activated'
                     AND json_extract(new.payload_json,'$.reason')='rewind_squash'
                BEGIN SELECT RAISE(ABORT,'fixture refused automatic squash'); END;",
                )?;
                Ok(())
            })
            .unwrap();
    }
    let close = actor
        .submit_turn(TurnRequest::new("Close transaction").with_explicit_squash(true))
        .await
        .unwrap();
    assert_eq!(close.status, RunStatus::Succeeded, "{result:?}");
    assert!(close.squash_triggered, "{result:?}");
    let activated = result == FoldResult::Activated;
    assert_eq!(
        matches!(&close.squash_outcome, Some(SquashOutcome::Executed { .. })),
        activated,
        "{result:?}"
    );
    let events: u64 = store
        .read_with(|db| {
            Ok(db.query_row(
                "SELECT COUNT(*) FROM event WHERE stream_id=?1 AND type='context.activated'
           AND json_extract(payload_json,'$.reason')='rewind_squash'",
                [sid.as_str()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(events, u64::from(activated), "{result:?}");
    if result == FoldResult::NoNativeAnchor {
        assert!(close.events.iter().any(|e| matches!(e,
            PersistentEvent::ProviderWarning { code, .. } if code == "REWIND_SQUASH_SKIPPED"
        )));
    }
    if result == FoldResult::PersistFailed {
        assert!(close.warnings.iter().any(|e| matches!(e,
            EphemeralNotification::ServerWarning { code, .. } if code == "SQUASH_PERSIST_ERROR"
        )));
    }
    assert!(close.cache_downgrades.is_empty(), "{result:?}");
    let follow = actor
        .submit_turn(TurnRequest::new("Observe cache following closure"))
        .await
        .unwrap();
    assert_eq!(follow.status, RunStatus::Succeeded, "{result:?}");
    assert_eq!(
        follow.cache_downgrades.len(),
        usize::from(!activated),
        "{result:?}: only a committed compaction may consume the still-pending validation"
    );
    if !activated {
        assert_eq!(follow.cache_downgrades[0].drop_percent, 60);
    }
    assert_eq!(close.hot_cache_preserved, !activated, "{result:?}");
    actor.shutdown().await.unwrap();
    store.shutdown().unwrap();
}

#[tokio::test]
async fn refused_native_anchor_keeps_pending_cache_validation() {
    run_deferred_guard(FoldResult::NoNativeAnchor).await;
}

#[tokio::test]
async fn failed_squash_persist_keeps_pending_cache_validation() {
    run_deferred_guard(FoldResult::PersistFailed).await;
}

#[tokio::test]
async fn actual_squash_clears_pending_cache_validation() {
    run_deferred_guard(FoldResult::Activated).await;
}
