//! W08 预取契约；假模型、临时工作区、无网络。
//! W08 prefetch contracts; fake model, temporary workspace, no network.
use harness_runtime::{prefetch::*, TierRouter, TierRouterConfig};
use harness_types::{
    events::PrefetchAction, BlobRef, Block, HarnessFeatures, InputId, PersistentEvent, ProviderId,
    SessionId, ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tempfile::TempDir;
#[derive(Default)]
struct Events(Mutex<Vec<PersistentEvent>>);
impl PrefetchEvents for Events {
    fn emit(&self, e: PersistentEvent) {
        self.0.lock().unwrap().push(e);
    }
}
struct Fake {
    delay: Duration,
    generation_delay: Duration,
    decision_budget: Duration,
    generation_dropped: Arc<AtomicBool>,
    decision: Result<PrefetchDecision, String>,
    prompts: Mutex<Vec<PrefetchPrompt>>,
    vision: Mutex<Vec<ResolvedVision>>,
    changed: Option<(std::path::PathBuf, String)>,
    dropped: Arc<AtomicBool>,
    can_see: bool,
}
type ResolvedVision = (Tier, String);
struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
impl Fake {
    fn new(decision: PrefetchDecision) -> Self {
        Self {
            delay: Duration::ZERO,
            generation_delay: Duration::ZERO,
            decision_budget: FAST_PASS_BUDGET,
            generation_dropped: Arc::new(AtomicBool::new(false)),
            decision: Ok(decision),
            prompts: Mutex::new(vec![]),
            vision: Mutex::new(vec![]),
            changed: None,
            dropped: Arc::new(AtomicBool::new(false)),
            can_see: true,
        }
    }
}
impl PrefetchModel for Fake {
    fn decision_budget(&self, _: &harness_runtime::ResolvedModelTarget) -> Duration {
        self.decision_budget
    }
    fn decide(&self, prompt: PrefetchPrompt) -> PrefetchFuture<Result<PrefetchDecision, String>> {
        self.prompts.lock().unwrap().push(prompt);
        let (d, result, changed, flag) = (
            self.delay,
            self.decision.clone(),
            self.changed.clone(),
            self.dropped.clone(),
        );
        Box::pin(async move {
            let _guard = DropFlag(flag);
            tokio::time::sleep(d).await;
            if let Some((path, text)) = changed {
                std::fs::write(path, text).unwrap();
            }
            result
        })
    }
    fn generate_slices(
        &self,
        _: PrefetchPrompt,
        slices: Vec<SliceCoordinate>,
    ) -> PrefetchFuture<Result<Vec<SliceCoordinate>, String>> {
        let delay = self.generation_delay;
        let flag = self.generation_dropped.clone();
        Box::pin(async move {
            let _guard = DropFlag(flag);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(slices)
        })
    }
    fn supports_vision(&self, _: &harness_runtime::ResolvedModelTarget) -> bool {
        self.can_see
    }
    fn extract_vision(
        &self,
        t: harness_runtime::ResolvedModelTarget,
        _: Vec<BlobRef>,
    ) -> PrefetchFuture<Result<String, String>> {
        self.vision.lock().unwrap().push((t.tier, t.model_id));
        Box::pin(async { Ok("Button: Save; dialog open".into()) })
    }
}
fn router() -> TierRouter {
    TierRouter::new(TierRouterConfig {
        session_id: SessionId::new("s"),
        baseline_tier: Tier::High,
        tier_bindings: [
            (Tier::Low, "flash"),
            (Tier::Med, "eye"),
            (Tier::High, "main"),
        ]
        .into_iter()
        .map(|(tier, model)| TierBindingInfo {
            tier,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fake"),
                model_id: model.into(),
                default_thinking: ThinkingLevel::Medium,
            },
            fallback: None,
        })
        .collect(),
        enabled_pool: vec![],
    })
    .unwrap()
}
fn input(dir: &TempDir) -> PrefetchInput {
    let bytes = b"first\r\nsecond\nthird\n";
    std::fs::write(dir.path().join("source.rs"), bytes).unwrap();
    PrefetchInput {
        input_id: InputId::new("i"),
        skip_prefetch: false,
        workspace_root: dir.path().to_owned(),
        ledger_and_notes: "active ledger".into(),
        hot_files: vec![HotFile {
            path: "source.rs".into(),
            current_blob_hash: BlobRef::from_bytes(bytes, "text/plain").blake3,
        }],
        recent_text_turns: vec!["old".into(), "previous".into(), "latest".into()],
        recent_tool_outputs: vec![],
        user_text: "fix source".into(),
        screenshots: vec![],
        main_supports_vision: true,
    }
}
fn coord(path: &str, start_line: u32, end_line: u32) -> SliceCoordinate {
    SliceCoordinate {
        path: path.into(),
        start_line,
        end_line,
        reason: "inspect".into(),
    }
}
fn slices(cs: Vec<SliceCoordinate>) -> PrefetchDecision {
    PrefetchDecision::Prefetch { slices: cs }
}
async fn run(fake: Arc<Fake>, i: PrefetchInput) -> PrefetchOutcome {
    SmartSlicePrefetcher::new(fake, Arc::new(Events::default()))
        .run(&HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() }, &router(), i)
        .await
}
#[tokio::test(start_paused = true)]
async fn disabled_is_zero_latency_without_model_or_route() {
    let dir = TempDir::new().unwrap();
    let i = input(&dir);
    let model = Arc::new(Fake::new(PrefetchDecision::Pass));
    let events = Arc::new(Events::default());
    let service = SmartSlicePrefetcher::new(model.clone(), events.clone());
    let start = tokio::time::Instant::now();
    let out = service
        .run(&HarnessFeatures::vanilla_classic(), &router(), i)
        .await;
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert!(model.prompts.lock().unwrap().is_empty());
    assert_eq!(events.0.lock().unwrap().len(), 1);
    assert!(matches!(
        out.event,
        PersistentEvent::PrefetchCompleted {
            duration_ms: 0,
            model_id: None,
            ..
        }
    ));
}
#[tokio::test(start_paused = true)]
async fn skip_prefetch_also_bypasses() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    i.skip_prefetch = true;
    let f = Arc::new(Fake::new(PrefetchDecision::Pass));
    assert_eq!(run(f.clone(), i).await.action, PrefetchAction::Skipped);
    assert!(f.prompts.lock().unwrap().is_empty());
}
#[tokio::test(start_paused = true)]
async fn pass_fast_channel_finishes_at_300ms_without_waiting_four_seconds() {
    let dir = TempDir::new().unwrap();
    let mut f = Fake::new(PrefetchDecision::Pass);
    f.delay = FAST_PASS_BUDGET;
    let start = tokio::time::Instant::now();
    let out = run(Arc::new(f), input(&dir)).await;
    assert_eq!(out.action, PrefetchAction::Pass);
    assert_eq!(start.elapsed(), FAST_PASS_BUDGET);
}
#[tokio::test(start_paused = true)]
async fn pass_returns_immediately_not_after_fast_budget() {
    let dir = TempDir::new().unwrap();
    let out = run(Arc::new(Fake::new(PrefetchDecision::Pass)), input(&dir)).await;
    assert!(matches!(
        out.event,
        PersistentEvent::PrefetchCompleted {
            duration_ms: 0..=1,
            ..
        }
    ));
}
#[tokio::test(start_paused = true)]
async fn timeout_drops_model_and_turn_continues_at_ten_seconds() {
    let dir = TempDir::new().unwrap();
    let mut f = Fake::new(slices(vec![coord("source.rs", 1, 2)]));
    f.delay = Duration::from_millis(200);
    f.generation_delay = Duration::from_secs(99);
    let f = Arc::new(f);
    let start = tokio::time::Instant::now();
    let out = run(f.clone(), input(&dir)).await;
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert_eq!(start.elapsed(), HARD_TIMEOUT);
    assert!(f.dropped.load(Ordering::SeqCst));
    assert!(f.generation_dropped.load(Ordering::SeqCst));
    let mut blocks = vec![Block::Text {
        text: "continue turn".into(),
    }];
    out.append_to(&mut blocks);
    assert_eq!(blocks.len(), 1);
    assert!(matches!(
        out.event,
        PersistentEvent::PrefetchCompleted {
            action: PrefetchAction::Skipped,
            duration_ms: 10000,
            ..
        }
    ));
}
#[tokio::test(start_paused = true)]
async fn excessive_cli_budget_cannot_extend_the_ten_second_total_deadline() {
    let dir = TempDir::new().unwrap();
    let mut fake = Fake::new(PrefetchDecision::Pass);
    fake.decision_budget = Duration::from_secs(20);
    fake.delay = Duration::from_secs(11);
    let fake = Arc::new(fake);
    let start = tokio::time::Instant::now();
    let out = run(fake.clone(), input(&dir)).await;
    assert_eq!(start.elapsed(), HARD_TIMEOUT);
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert!(fake.dropped.load(Ordering::SeqCst));
    assert!(matches!(out.event, PersistentEvent::PrefetchCompleted {
        action: PrefetchAction::Skipped, duration_ms: 10000,
        reason: Some(ref reason), ..
    } if reason.contains("deadline exceeded")));
    let mut blocks = vec![Block::Text { text: "main turn continues".into() }];
    out.append_to(&mut blocks);
    assert_eq!(blocks.len(), 1);
}

#[tokio::test]
async fn late_pass_is_cancelled_at_300ms() {
    let dir = TempDir::new().unwrap();
    let mut f = Fake::new(PrefetchDecision::Pass);
    f.delay = Duration::from_millis(800);
    let f = Arc::new(f);
    let clock = Arc::new(harness_types::ManualClock::new(0));
    let prefetch = SmartSlicePrefetcher::new(f.clone(), Arc::new(Events::default()))
        .with_clock(clock.clone());
    let features = HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() };
    let router = router();
    let work = prefetch.run(&features, &router, input(&dir));
    tokio::pin!(work);
    // Poll the classifier and arm its timer before advancing virtual time.
    for delta in [0, 299] {
        clock.advance_ms(delta);
        std::future::poll_fn(|cx| {
            assert!(std::future::Future::poll(work.as_mut(), cx).is_pending());
            std::task::Poll::Ready(())
        }).await;
    }
    clock.advance_ms(1);
    let out = work.await;
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert!(matches!(out.event, PersistentEvent::PrefetchCompleted { duration_ms: 300, .. }));
    assert!(f.dropped.load(Ordering::SeqCst));
    assert!(!f.generation_dropped.load(Ordering::SeqCst));
}
#[tokio::test(start_paused = true)]
async fn no_action_before_deadline_passes_without_generating_slices() {
    let dir = TempDir::new().unwrap();
    let mut f = Fake::new(slices(vec![coord("source.rs", 1, 2)]));
    f.delay = Duration::from_secs(99);
    let f = Arc::new(f);
    let start = tokio::time::Instant::now();
    let out = run(f.clone(), input(&dir)).await;
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert_eq!(start.elapsed(), FAST_PASS_BUDGET);
    assert!(f.dropped.load(Ordering::SeqCst));
    assert!(!f.generation_dropped.load(Ordering::SeqCst));
    assert!(out.slices.is_empty());
}
#[tokio::test]
async fn opted_in_prefetch_can_generate_after_300ms() {
    let dir = TempDir::new().unwrap();
    let mut f = Fake::new(slices(vec![coord("source.rs", 1, 2)]));
    f.delay = Duration::from_millis(20);
    f.generation_delay = Duration::from_millis(350);
    let out = run(Arc::new(f), input(&dir)).await;
    assert_eq!(out.action, PrefetchAction::Prefetch);
    assert_eq!(out.slices.len(), 1);
}
#[tokio::test]
async fn coordinates_are_real_verbatim_lines_with_raw_byte_revision() {
    let dir = TempDir::new().unwrap();
    let i = input(&dir);
    let hash = i.hot_files[0].current_blob_hash.clone();
    let out = run(
        Arc::new(Fake::new(slices(vec![coord("source.rs", 1, 2)]))),
        i,
    )
    .await;
    assert_eq!(out.action, PrefetchAction::Prefetch);
    assert_eq!(out.slices[0].verbatim_lines, "first\r\nsecond\n");
    assert_eq!(out.slices[0].rev_short, hash[..8]);
    assert_eq!(out.slices[0].start_line, 1);
    assert_eq!(out.slices[0].end_line, 2);
    let mut blocks = vec![];
    out.append_to(&mut blocks);
    assert!(matches!(&blocks[0], Block::PrefetchedContext { .. }));
    if let PersistentEvent::PrefetchCompleted {
        slices,
        tier,
        model_id,
        ..
    } = out.event
    {
        assert_eq!(slices[0].rev_short, hash[..8]);
        assert_eq!(tier, Tier::Low);
        assert_eq!(model_id.as_deref(), Some("flash"));
    } else {
        panic!("missing event");
    }
}
#[tokio::test]
async fn out_of_range_end_is_clamped_but_invalid_start_and_reverse_rejected() {
    let dir = TempDir::new().unwrap();
    let i = input(&dir);
    let out = run(
        Arc::new(Fake::new(slices(vec![
            coord("source.rs", 2, u32::MAX),
            coord("source.rs", 0, 1),
            coord("source.rs", 99, 100),
            coord("source.rs", 3, 2),
        ]))),
        i,
    )
    .await;
    assert_eq!(out.slices.len(), 1);
    assert_eq!(out.slices[0].end_line, 3);
    assert_eq!(out.diagnostics.len(), 3);
}
#[tokio::test]
async fn changed_file_is_rejected_even_when_model_coordinates_are_valid() {
    let dir = TempDir::new().unwrap();
    let i = input(&dir);
    let mut f = Fake::new(slices(vec![coord("source.rs", 1, 2)]));
    f.changed = Some((dir.path().join("source.rs"), "changed\n".into()));
    let out = run(Arc::new(f), i).await;
    assert!(out.slices.is_empty());
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert!(matches!(out.event, PersistentEvent::PrefetchCompleted { reason: Some(_), .. }));
}
#[tokio::test]
async fn path_escape_and_unknown_workset_file_are_rejected() {
    let dir = TempDir::new().unwrap();
    let i = input(&dir);
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret"), "secret").unwrap();
    std::fs::write(dir.path().join("unknown"), "unknown").unwrap();
    let out = run(
        Arc::new(Fake::new(slices(vec![
            coord("../secret", 1, 1),
            coord(&outside.path().join("secret").to_string_lossy(), 1, 1),
            coord("unknown", 1, 1),
        ]))),
        i,
    )
    .await;
    assert!(out.slices.is_empty());
    assert_eq!(out.diagnostics.len(), 3);
}
#[tokio::test]
async fn binary_and_empty_files_are_rejected() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    for (name, data) in [("binary", vec![255, 0]), ("empty", vec![])] {
        std::fs::write(dir.path().join(name), &data).unwrap();
        i.hot_files.push(HotFile {
            path: name.into(),
            current_blob_hash: BlobRef::from_bytes(&data, "text/plain").blake3,
        });
    }
    let out = run(
        Arc::new(Fake::new(slices(vec![
            coord("binary", 1, 1),
            coord("empty", 1, 1),
        ]))),
        i,
    )
    .await;
    assert!(out.slices.is_empty());
    assert_eq!(out.diagnostics.len(), 2);
}
#[tokio::test]
async fn low_off_route_preserves_main_router_and_limits_prompt() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    i.ledger_and_notes = "界".repeat(10000);
    let f = Arc::new(Fake::new(PrefetchDecision::Pass));
    let router = router();
    let before = router.active().clone();
    SmartSlicePrefetcher::new(f.clone(), Arc::new(Events::default()))
        .run(&HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() }, &router, i)
        .await;
    let p = f.prompts.lock().unwrap();
    let p = &p[0];
    assert_eq!(p.target.tier, Tier::Low);
    assert_eq!(p.target.model_id, "flash");
    assert_eq!(p.target.thinking, ThinkingLevel::Off);
    assert_eq!(p.recent_text_turns.len(), 2);
    assert!(
        p.user_text.len()
            + p.ledger_and_notes.len()
            + p.recent_text_turns.iter().map(String::len).sum::<usize>()
            <= 16384
    );
    assert_eq!(router.active(), &before);
}
#[tokio::test]
async fn model_errors_fail_open_and_emit_once() {
    let dir = TempDir::new().unwrap();
    let mut f = Fake::new(PrefetchDecision::Pass);
    f.decision = Err("untrusted secret error".into());
    let events = Arc::new(Events::default());
    let out = SmartSlicePrefetcher::new(Arc::new(f), events.clone())
        .run(&HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() }, &router(), input(&dir))
        .await;
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert_eq!(events.0.lock().unwrap().len(), 1);
    assert!(!out.diagnostics.join("").contains("secret"));
}
#[tokio::test]
async fn med_vision_borrow_only_when_main_lacks_vision() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    i.main_supports_vision = false;
    i.screenshots
        .push(BlobRef::from_bytes(b"fake image", "image/png"));
    let f = Arc::new(Fake::new(PrefetchDecision::Pass));
    let out = run(f.clone(), i.clone()).await;
    assert_eq!(*f.vision.lock().unwrap(), vec![(Tier::Med, "eye".into())]);
    assert!(out.vision_text.unwrap().contains("Save"));
    i.main_supports_vision = true;
    run(f.clone(), i).await;
    assert_eq!(f.vision.lock().unwrap().len(), 1);
}
#[tokio::test]
async fn vision_unavailable_is_explicit_not_silently_claimed() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    i.main_supports_vision = false;
    i.screenshots.push(BlobRef::from_bytes(b"x", "image/png"));
    let mut f = Fake::new(PrefetchDecision::Pass);
    f.can_see = false;
    let out = run(Arc::new(f), i).await;
    assert!(out.vision_text.is_none());
    assert!(out.diagnostics[0].contains("vision"));
}
#[tokio::test]
async fn slice_count_and_lines_are_bounded() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    let text = "line\n".repeat(500);
    std::fs::write(dir.path().join("source.rs"), &text).unwrap();
    i.hot_files[0].current_blob_hash = BlobRef::from_bytes(text.as_bytes(), "text/plain").blake3;
    let out = run(
        Arc::new(Fake::new(slices(vec![coord("source.rs", 1, 500); 40]))),
        i,
    )
    .await;
    assert_eq!(out.slices.len(), 16);
    assert!(out.slices.iter().all(|s| s.end_line == 200));
}
#[tokio::test]
async fn symlink_or_junction_escape_is_rejected() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    let outside = TempDir::new().unwrap();
    let secret = outside.path().join("secret.rs");
    std::fs::write(&secret, "outside\n").unwrap();
    let link = dir.path().join("link");
    // Windows junction 不需要符号链接权限，保证此边界不被跳过。
    // Windows junctions need no symlink privilege, so this boundary is never skipped.
    #[cfg(windows)]
    {
        let output = harness_process::command("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "junction creation failed: {:?}",
            output
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    i.hot_files.push(HotFile {
        path: "link/secret.rs".into(),
        current_blob_hash: BlobRef::from_bytes(b"outside\n", "text/plain").blake3,
    });
    let out = run(
        Arc::new(Fake::new(slices(vec![coord("link/secret.rs", 1, 1)]))),
        i,
    )
    .await;
    assert!(out.slices.is_empty());
    assert!(!out.diagnostics.is_empty());
}
#[tokio::test]
async fn oversized_file_and_output_are_rejected() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    let huge = "x".repeat(2 * 1024 * 1024 + 1);
    std::fs::write(dir.path().join("huge"), &huge).unwrap();
    i.hot_files.push(HotFile {
        path: "huge".into(),
        current_blob_hash: BlobRef::from_bytes(huge.as_bytes(), "text/plain").blake3,
    });
    let long_line = "x".repeat(65537);
    std::fs::write(dir.path().join("long"), &long_line).unwrap();
    i.hot_files.push(HotFile {
        path: "long".into(),
        current_blob_hash: BlobRef::from_bytes(long_line.as_bytes(), "text/plain").blake3,
    });
    let out = run(
        Arc::new(Fake::new(slices(vec![
            coord("huge", 1, 1),
            coord("long", 1, 1),
        ]))),
        i,
    )
    .await;
    assert!(out.slices.is_empty());
    assert_eq!(out.diagnostics.len(), 2);
}
#[tokio::test]
async fn prompt_metadata_and_text_share_one_budget() {
    let dir = TempDir::new().unwrap();
    let mut i = input(&dir);
    i.hot_files = (0..100)
        .map(|_| HotFile {
            path: "p".repeat(500),
            current_blob_hash: "a".repeat(64),
        })
        .collect();
    i.user_text = "u".repeat(20000);
    let f = Arc::new(Fake::new(PrefetchDecision::Pass));
    run(f.clone(), i).await;
    let prompts = f.prompts.lock().unwrap();
    let p = &prompts[0];
    let metadata: usize = p
        .hot_files
        .iter()
        .map(|f| f.path.len() + f.current_blob_hash.len() + 32)
        .sum();
    assert!(
        metadata
            + p.user_text.len()
            + p.ledger_and_notes.len()
            + p.recent_text_turns.iter().map(String::len).sum::<usize>()
            <= 16384
    );
    assert!(p.user_text.len() >= 8192);
}
#[tokio::test]
async fn missing_low_binding_does_not_fallback_to_main() {
    let dir = TempDir::new().unwrap();
    let router = TierRouter::new(TierRouterConfig {
        session_id: SessionId::new("s"),
        baseline_tier: Tier::High,
        tier_bindings: vec![TierBindingInfo {
            tier: Tier::High,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fake"),
                model_id: "main".into(),
                default_thinking: ThinkingLevel::High,
            },
            fallback: None,
        }],
        enabled_pool: vec![],
    })
    .unwrap();
    let f = Arc::new(Fake::new(PrefetchDecision::Pass));
    let out = SmartSlicePrefetcher::new(f.clone(), Arc::new(Events::default()))
        .run(&HarnessFeatures { enable_prefetch: true, ..HarnessFeatures::ultra_saver() }, &router, input(&dir))
        .await;
    assert_eq!(out.action, PrefetchAction::Skipped);
    assert!(f.prompts.lock().unwrap().is_empty());
    assert!(!out.diagnostics.is_empty());
}
