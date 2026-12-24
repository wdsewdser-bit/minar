//! Agent windows and rejection events; fake provider only, no network.
use std::sync::{Arc, Mutex};

use harness_runtime::prefetch::*;
use harness_runtime::{TierRouter, TierRouterConfig};
use harness_types::events::PrefetchAction;
use harness_types::{
    BlobRef, HarnessFeatures, InputId, PersistentEvent, ProviderId, SessionId, ThinkingLevel, Tier, TierBindingInfo,
    TierBindingTarget,
};

struct Model(PrefetchAgentResult);
impl PrefetchModel for Model {
    fn decide(&self, _: PrefetchPrompt) -> PrefetchFuture<Result<PrefetchDecision, String>> {
        let result = self.0.clone();
        Box::pin(async move { Ok(PrefetchDecision::AgentNote(result)) })
    }
}
#[derive(Default)]
struct Events(Mutex<Vec<PersistentEvent>>);
impl PrefetchEvents for Events {
    fn emit(&self, e: PersistentEvent) {
        self.0.lock().unwrap().push(e);
    }
}
fn router() -> TierRouter {
    TierRouter::new(TierRouterConfig {
        session_id: SessionId::new("windows"),
        baseline_tier: Tier::High,
        tier_bindings: [Tier::Low, Tier::Med, Tier::High]
            .into_iter()
            .map(|tier| TierBindingInfo {
                tier,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("fake"),
                    model_id: "fake".into(),
                    default_thinking: ThinkingLevel::Off,
                },
                fallback: None,
            })
            .collect(),
        enabled_pool: vec![],
    })
    .unwrap()
}
fn coord(path: &str, start: u32, end: u32) -> SliceCoordinate {
    SliceCoordinate { path: path.into(), start_line: start, end_line: end, reason: String::new() }
}
async fn run(coords: Vec<SliceCoordinate>) -> PrefetchOutcome {
    let dir = tempfile::tempdir().unwrap();
    let content = (1..=600).map(|n| format!("disk line {n}\n")).collect::<String>();
    std::fs::write(dir.path().join("scheduler.rs"), &content).unwrap();
    let model = Arc::new(Model(PrefetchAgentResult {
        conclusion: "scheduler.rs:480\n判断：检查该处边界条件。".into(),
        cited_slices: coords,
        duration_ms: 1,
        token_usage: None,
        timed_out: false,
        partial: false,
    }));
    let events = Arc::new(Events::default());
    SmartSlicePrefetcher::new(model, events)
        .run(
            &HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() },
            &router(),
            PrefetchInput {
                input_id: InputId::new("window-input"),
                skip_prefetch: false,
                workspace_root: dir.path().into(),
                ledger_and_notes: String::new(),
                hot_files: vec![HotFile {
                    path: "scheduler.rs".into(),
                    current_blob_hash: BlobRef::from_bytes(content.as_bytes(), "text/plain").blake3,
                }],
                recent_text_turns: vec![],
                recent_tool_outputs: vec![],
                user_text: "检查 scheduler.rs".into(),
                screenshots: vec![],
                main_supports_vision: true,
            },
        )
        .await
}
#[tokio::test]
async fn agent_note_and_outcome_share_the_actual_runtime_window() {
    let out = run(vec![coord("scheduler.rs", 480, 480)]).await;
    assert_eq!(out.action, PrefetchAction::Prefetch);
    assert!(out.slices.is_empty());
    let w = &out.outcome_slices[0];
    assert_eq!((w.start_line, w.end_line), (468, 492));
    assert_eq!(w.verbatim_lines, (468..=492).map(|n| format!("disk line {n}\n")).collect::<String>());
    let note = &out.harness_notes[0].1;
    assert!(note.contains("由 Harness 运行时从磁盘读取的原文"));
    assert!(note.contains("覆盖 468–492 行"));
    assert!(note.contains("480: disk line 480\n"));
    match out.event {
        PersistentEvent::PrefetchCompleted { slices, .. } => {
            assert_eq!(slices.len(), 1);
            assert_eq!((slices[0].start_line, slices[0].end_line), (468, 492));
        }
        _ => panic!("wrong event"),
    }
}
#[tokio::test]
async fn invalid_agent_citations_emit_rejection_event_without_fake_note() {
    let out = run(vec![coord("scheduler.rs", 601, 601), coord("missing.rs", 1, 1), coord("../escape.rs", 1, 1)]).await;
    assert!(out.outcome_slices.is_empty());
    assert!(out.harness_notes.is_empty());
    assert_eq!(out.diagnostics.len(), 3);
    match out.event {
        PersistentEvent::PrefetchCompleted { reason, slices, .. } => {
            let reason = reason.unwrap();
            assert!(reason.contains("citation rejected:"));
            assert!(
                reason.contains("scheduler.rs:601-601")
                    && reason.contains("missing.rs:1-1")
                    && reason.contains("../escape.rs:1-1")
            );
            assert!(slices.is_empty());
        }
        _ => panic!("wrong event"),
    }
}

struct LocalModel;
impl PrefetchModel for LocalModel {
    fn decide(&self, _: PrefetchPrompt) -> PrefetchFuture<Result<PrefetchDecision, String>> {
        Box::pin(async {
            Ok(PrefetchDecision::LocalNote { slices: vec![coord("scheduler.rs", 468, 492)], explicit_files: vec![] })
        })
    }
}
#[tokio::test]
async fn local_note_is_numbered_disk_only_without_child_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let content = (1..=600).map(|n| format!("disk {n}\n")).collect::<String>();
    std::fs::write(dir.path().join("scheduler.rs"), &content).unwrap();
    let input = PrefetchInput {
        input_id: InputId::new("local"),
        skip_prefetch: false,
        workspace_root: dir.path().into(),
        ledger_and_notes: String::new(),
        hot_files: vec![HotFile {
            path: "scheduler.rs".into(),
            current_blob_hash: BlobRef::from_bytes(content.as_bytes(), "text/plain").blake3,
        }],
        recent_text_turns: vec![],
        recent_tool_outputs: vec![],
        user_text: "scheduler.rs:480".into(),
        screenshots: vec![],
        main_supports_vision: true,
    };
    let out = SmartSlicePrefetcher::new(Arc::new(LocalModel), Arc::new(Events::default()))
        .run(&HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() }, &router(), input)
        .await;
    assert_eq!(out.action, PrefetchAction::Prefetch);
    assert!(out.slices.is_empty());
    assert!(out.agent_meta.is_none());
    let note = &out.harness_notes[0].1;
    assert!(note.contains("480: disk 480"));
    assert!(note.contains("无子代理"));
    assert!(!note.contains("## 子代理推断"));
    assert!(note.contains("非上一轮"));
    assert_eq!(out.outcome_slices[0].start_line, 468);
    assert_eq!(out.outcome_slices[0].end_line, 492);
}
