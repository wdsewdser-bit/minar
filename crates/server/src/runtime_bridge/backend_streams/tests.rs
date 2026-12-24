use super::super::w11_review_tests::Fixture;
use super::*;
use std::{future::Future, time::Instant};

type Item = std::result::Result<ModelEvent, ProviderError>;

const KIND: &str = "claude-bridge";

fn text(value: &str) -> ModelEvent {
    ModelEvent::TextDelta { text: value.into() }
}

fn finished() -> ModelEvent {
    ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }
}

fn fence() -> ModelEvent {
    ModelEvent::NativeItemCaptured {
        item: harness_types::NativeItem {
            backend: KIND.into(),
            kind: "keeper_fence".into(),
            payload: json!({"deploy_id":1}),
        },
    }
}

fn checkpoint(native_ref: &str) -> BackendEvent {
    BackendEvent::CheckpointCaptured { backend_checkpoint_ref: native_ref.into() }
}

/// The live stream of one step that answers with `events`.
pub(in crate::runtime_bridge) fn live_stream(f: &Fixture, sid: &str, run: &str, events: Vec<Item>) -> ModelStream {
    let identity = StepIdentity {
        provider_id: "test".into(),
        kind: "test".into(),
        ttl_secs: 0,
        model_id: "one".into(),
        effective_model_id: "one".into(),
        quota_bucket_id: QuotaBucketId::new("test:api"),
        window: StepWindow::default(),
        thinking: ThinkingLevel::Off,
        route: "api".into(),
        billing_profile: harness_types::UsageBillingProfile::Unknown,
        session_constraint_revision: None,
    };
    let inner = Box::pin(futures_util::stream::iter(events));
    let ids = StepIds { session: sid.into(), run: run.into(), step: "step".into() };
    let live = Arc::new(Mutex::new(TurnLiveState::new(sid, format!("msg_{run}"))));
    LiveBridgeStream::new(inner, f.service.dispatcher.clone(), ids, live, &identity).into_stream()
}

/// The adapter of a native CLI turn that answers with `events` and ends with the native reference "tail".
fn backend_stream(f: &Fixture, sid: &str, ack: Option<u64>, events: Vec<BackendEvent>) -> ModelStream {
    BackendStreamAdapter {
        inner: Box::pin(futures_util::stream::iter(events.into_iter().map(Ok))),
        dispatcher: f.service.dispatcher.clone(),
        session_id: sid.into(),
        run_id: "run".into(),
        expected_resume_ref: None,
        resume_ref_of: Arc::new(|raw| Some(if raw.is_empty() { "tail" } else { raw }.to_owned())),
        checkpoint_sink: Some(BackendCheckpointSink {
            store: f.service.store.clone(),
            session_id: sid.into(),
            backend_kind: KIND.into(),
        }),
        persisted_ref: None,
        warned_divergence: false,
        checkpoints_committed: true,
        pending_context_ack: ack,
    }
    .into_stream()
}

/// A transaction that keeps the writer busy until it is told to go on.
pub(in crate::runtime_bridge) struct SlowCommit {
    release: std::sync::mpsc::SyncSender<()>,
    writer: std::thread::JoinHandle<()>,
}

impl SlowCommit {
    pub(in crate::runtime_bridge) fn start(f: &Fixture) -> Self {
        let (holding, held) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let store = f.service.store.clone();
        let writer = std::thread::spawn(move || {
            let slow = store.write_with(move |_, _| {
                holding.send(()).unwrap();
                let _ = released.recv_timeout(Duration::from_secs(10));
                Ok(())
            });
            slow.unwrap();
        });
        held.recv().unwrap();
        Self { release, writer }
    }

    pub(in crate::runtime_bridge) fn finish(self) {
        self.release.send(()).unwrap();
        self.writer.join().unwrap();
    }
}

/// Poll a future to its end while no transaction can commit. A poll that waits for one is stuck until the slow commit
/// gives up. `after_poll` sees what is already committed at that point.
pub(in crate::runtime_bridge) async fn poll_with_a_busy_writer<F: Future>(
    f: &Fixture,
    future: F,
    after_poll: impl Fn(),
) -> F::Output {
    let mut future = std::pin::pin!(future);
    loop {
        let slow = SlowCommit::start(f);
        let started = Instant::now();
        let polled = futures_util::poll!(future.as_mut());
        assert!(started.elapsed() < Duration::from_secs(5), "the worker thread waited for the database");
        after_poll();
        slow.finish();
        match polled {
            Poll::Ready(output) => return output,
            Poll::Pending => tokio::time::sleep(Duration::from_millis(2)).await,
        }
    }
}

/// Run `stream` to its end on the only worker thread while a slow transaction holds the writer.
async fn run_behind_a_slow_commit(f: &Fixture, case: &str, mut stream: ModelStream) -> Vec<Item> {
    let slow = SlowCommit::start(f);
    let (started, reading) = oneshot::channel();
    let events = tokio::spawn(async move {
        started.send(()).unwrap();
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        events
    });
    reading.await.unwrap();
    // This thread is not the worker, so it can wait without a timer, which a blocked worker would not drive.
    let (ran, other_task) = std::sync::mpsc::sync_channel(1);
    tokio::spawn(async move { ran.send(()).unwrap() });
    let worker_is_free = other_task.recv_timeout(Duration::from_secs(2)).is_ok();
    let waits = !events.is_finished();
    slow.finish();
    assert!(worker_is_free, "{case}: the stream held the worker thread while it waited for the database");
    assert!(waits, "{case}: the stream went on before its writes were committed");
    events.await.unwrap()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_live_stream_waits_for_the_database_off_the_worker_thread() {
    let f = Fixture::new();
    let sid = f.create();
    let broken = || Err(ProviderError::Transport { message: "broken".into(), retryable: false });
    for (case, events, passed_on) in [
        ("finished", vec![Ok(text("a")), Ok(finished())], 2),
        ("error", vec![Ok(text("b")), broken()], 2),
        ("end", vec![Ok(text("c"))], 1),
        ("fence", vec![Ok(text("d")), Ok(fence()), Ok(text("e"))], 3),
        ("context size", vec![Ok(ModelEvent::ContextSnapshot { input_tokens: 7 })], 1),
    ] {
        let out = run_behind_a_slow_commit(&f, case, live_stream(&f, &sid, "run", events)).await;
        assert_eq!(out.len(), passed_on, "{case}: {out:?}");
        if case == "fence" {
            let Ok(ModelEvent::NativeItemCaptured { item }) = &out[1] else { panic!("no fence: {out:?}") };
            assert_eq!(item.payload["live"]["state"]["text"], "d", "the cut must carry the text before it");
        }
    }
    let texts: Vec<_> = f.events(&sid, "message.part").iter().map(|part| part["text"].clone()).collect();
    assert_eq!(texts, ["a", "b", "c", "d", "e"]);
    assert_eq!(f.events(&sid, "context.usage")[0]["context_tokens"], 7);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_native_backend_stream_waits_for_the_database_off_the_worker_thread() {
    let f = Fixture::new();
    let sid = f.create();
    let saved_ref = || load_backend_resume(&f.service.store, KIND, &sid).unwrap();
    let out = run_behind_a_slow_commit(&f, "checkpoint", backend_stream(&f, &sid, None, vec![checkpoint("one")])).await;
    assert!(out.is_empty());
    assert_eq!(saved_ref().as_deref(), Some("tail"), "the reference at the end of the turn is the latest one");
    let warning = BackendEvent::Warning { message: "slow start".into() };
    run_behind_a_slow_commit(&f, "warning", backend_stream(&f, &sid, None, vec![warning])).await;
    assert_eq!(f.events(&sid, "provider.warning")[0]["message"], "slow start");
    let end = vec![BackendEvent::Model(finished())];
    let out = run_behind_a_slow_commit(&f, "context ack", backend_stream(&f, &sid, Some(9), end)).await;
    assert_eq!(out, [Ok(finished())]);
    let key = format!("context_ack:{KIND}:{sid}");
    let acked = f.service.store.read_with(|c| harness_store::meta::get_raw(c, &key)).unwrap();
    assert_eq!(acked.as_deref(), Some("9"));
}

#[test]
fn a_bridge_warning_is_stored_with_its_code() {
    for (message, code) in [
        ("[TAIL_STRIP_SKIPPED] quota_query_draining", json!("TAIL_STRIP_SKIPPED")),
        ("AGY_RESIDENT_FALLBACK: no prompt yet", json!("AGY_RESIDENT_FALLBACK")),
        ("slow start: retrying", Value::Null),
        ("[note] text", Value::Null),
    ] {
        let payload = warning_payload(message);
        assert_eq!((&payload["code"], &payload["message"]), (&code, &json!(message)));
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_of_a_dropped_stream_keep_their_place_before_later_ones() {
    let f = Fixture::new();
    let sid = f.create();
    let slow = SlowCommit::start(&f);
    let mut cancelled = backend_stream(&f, &sid, None, vec![checkpoint("old"), BackendEvent::Model(text("late"))]);
    assert!(futures_util::poll!(cancelled.next()).is_pending());
    drop(cancelled);
    let sink =
        BackendCheckpointSink { store: f.service.store.clone(), session_id: sid.clone(), backend_kind: KIND.into() };
    let mut next_turn = Box::pin(sink.save_native_ref("new", "next"));
    assert!(futures_util::poll!(&mut next_turn).is_pending());
    slow.finish();
    assert!(next_turn.await);
    assert_eq!(load_backend_resume(&f.service.store, KIND, &sid).unwrap().as_deref(), Some("new"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_write_withholds_the_hot_switch_cut_but_not_the_answer() {
    let f = Fixture::new();
    let sid = f.create();
    let answer = [Ok(text("a")), Ok(text("b"))];
    // Nothing can be written for a session that does not exist.
    let events = vec![Ok(text("a")), Ok(fence()), Ok(text("b"))];
    assert_eq!(live_stream(&f, "missing", "run", events).collect::<Vec<_>>().await, answer);
    let broken = "CREATE TEMP TRIGGER no_native_ref BEFORE INSERT ON meta WHEN NEW.key LIKE 'provider_resume:%'
                  BEGIN SELECT RAISE(ABORT, 'injected'); END;";
    f.service.store.write_with(move |tx, _| Ok(tx.execute_batch(broken)?)).unwrap();
    let events = [
        BackendEvent::Model(text("a")),
        checkpoint("one"),
        BackendEvent::Model(fence()),
        BackendEvent::Model(text("b")),
    ];
    assert_eq!(backend_stream(&f, &sid, None, events.into()).collect::<Vec<_>>().await, answer);
}
