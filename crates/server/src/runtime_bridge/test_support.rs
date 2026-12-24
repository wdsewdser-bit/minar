//! The fixture of the runtime tests: a service with a store of its own and a scripted model.

use super::*;
use harness_providers::{BoxFuture as ProviderFuture, ModelStream as ProviderStream};
use harness_store::StoreConfig;
use harness_types::WireRequest;
use std::collections::VecDeque;
#[derive(Default)]
pub(super) struct Model {
    pub(super) requests: Mutex<Vec<PreparedRequest>>,
    pub(super) started_requests: Mutex<Vec<String>>,
    pub(super) scripts: Mutex<VecDeque<Vec<ModelEvent>>>,
    pub(super) failure: Mutex<Option<ProviderError>>,
    pub(super) failure_after_script: Mutex<Option<ProviderError>>,
    pub(super) pause_after_first: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub(super) caps: Mutex<Option<RequestCapabilities>>,
}
impl RequestProvider for Model {
    fn capabilities(&self) -> RequestCapabilities {
        self.caps.lock().unwrap().clone().unwrap_or_default()
    }
    fn prepare(&self, request: PreparedRequest) -> std::result::Result<WireRequest, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(WireRequest {
            request_key: request.run_id.to_string(),
            provider_id: request.provider_id,
            model_id: request.model_id,
            wire_hash: "test".into(),
            payload: json!({}),
        })
    }
    fn start(
        &self,
        request: WireRequest,
        _: CancellationToken,
    ) -> ProviderFuture<std::result::Result<ProviderStream, ProviderError>> {
        self.started_requests.lock().unwrap().push(request.request_key);
        if let Some(error) = self.failure.lock().unwrap().take() {
            return Box::pin(async move { Err(error) });
        }
        let events = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        let terminal = match self.failure_after_script.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(ModelEvent::Finished { finish_reason: "stop".into(), native_finish_reason: None }),
        };
        let events = events.into_iter().map(Ok).chain(std::iter::once(terminal));
        let gate = self.pause_after_first.lock().unwrap().take();
        Box::pin(async move {
            let stream =
                futures_util::stream::unfold((events, gate, false), |(mut events, gate, yielded)| async move {
                    if yielded {
                        if let Some(gate) = &gate {
                            gate.notified().await;
                        }
                    }
                    events.next().map(|event| (event, (events, gate, true)))
                });
            Ok(Box::pin(stream) as ProviderStream)
        })
    }
}
// Keep directory ownership outside the test future, until the Tokio runtime itself
// has shut down. A canceled input can still be finalizing on its detached task when
// the actor returns shutdown; that task may hold the last SQLite read connection.
static FIXTURE_TESTS: std::sync::LazyLock<Mutex<HashMap<tokio::runtime::Id, Vec<FixtureResources>>>> =
    std::sync::LazyLock::new(Mutex::default);
type Restarts = Arc<Mutex<Vec<Arc<RuntimeService>>>>;
struct FixtureResources {
    service: Arc<RuntimeService>,
    restarts: Restarts,
    dir: tempfile::TempDir,
}
async fn shutdown_services(service: &RuntimeService, restarts: &Restarts) {
    let extra = std::mem::take(&mut *restarts.lock().unwrap());
    service.shutdown().await;
    for svc in extra {
        svc.shutdown().await;
    }
}
pub(crate) fn run_fixture_test<T>(
    multi: bool,
    workers: Option<usize>,
    paused: bool,
    body: impl std::future::Future<Output = T>,
) -> T {
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
    let mut builder =
        if multi { tokio::runtime::Builder::new_multi_thread() } else { tokio::runtime::Builder::new_current_thread() };
    if let Some(workers) = workers {
        builder.worker_threads(workers);
    }
    let runtime = builder.enable_all().start_paused(paused).build().unwrap();
    let id = runtime.handle().id();
    FIXTURE_TESTS.lock().unwrap().insert(id, Vec::new());

    let body = catch_unwind(AssertUnwindSafe(|| runtime.block_on(body)));
    let fixtures = FIXTURE_TESTS.lock().unwrap().remove(&id).unwrap();
    let shutdown = catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(async {
            for fixture in &fixtures {
                shutdown_services(&fixture.service, &fixture.restarts).await;
            }
        })
    }));

    // This joins/aborts even detached work not owned by a SessionActor. Only now
    // can dropping the last service/Store reliably release all Windows handles.
    drop(runtime);
    let dirs: Vec<_> = fixtures.into_iter().map(|f| f.dir).collect();
    let errors: Vec<_> = dirs
        .into_iter()
        .filter_map(|dir| {
            let path = dir.path().to_owned();
            dir.close().err().map(|error| format!("{path:?}: {error}"))
        })
        .collect();
    if !errors.is_empty() {
        if body.is_err() || shutdown.is_err() {
            eprintln!("could not close runtime fixtures: {}", errors.join("; "));
        } else {
            panic!("could not close runtime fixtures: {}", errors.join("; "));
        }
    }
    if let Err(panic) = shutdown {
        if body.is_ok() {
            resume_unwind(panic);
        }
        eprintln!("fixture shutdown also panicked");
    }
    body.unwrap_or_else(|panic| resume_unwind(panic))
}
pub(super) struct FixtureDir {
    path: PathBuf,
    // Synchronous Store-only tests have no runtime scope and own their directory.
    owned: Option<tempfile::TempDir>,
}
impl FixtureDir {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}
impl Drop for FixtureDir {
    fn drop(&mut self) {
        if let Some(dir) = self.owned.take() {
            if let Err(error) = dir.close() {
                if std::thread::panicking() {
                    eprintln!("could not close runtime fixture {:?}: {error}", self.path);
                } else {
                    panic!("could not close runtime fixture {:?}: {error}", self.path);
                }
            }
        }
    }
}
pub(super) struct Fixture {
    pub(super) service: Arc<RuntimeService>,
    pub(super) model: Arc<Model>,
    pub(super) admin: Device,
    pub(super) restarts: Restarts,
    pub(super) _dir: FixtureDir,
}
impl Fixture {
    // Use explicitly only to exercise shutdown/restart as part of a test scenario.
    pub(super) async fn shutdown(&self) {
        shutdown_services(&self.service, &self.restarts).await;
    }

    pub(super) fn new() -> Self {
        Self::with_clock(Arc::new(harness_types::SystemClock))
    }

    pub(super) fn with_clock(clock: Arc<dyn harness_types::Clock>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = StoreConfig::new(dir.path().join("data"));
        config.simulated_free_bytes = Some(10 * 1024 * 1024 * 1024);
        let store = Store::open(config).unwrap();
        let dispatcher = Dispatcher::new(store.clone()).unwrap();
        let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()).with_clock(clock));
        let model = Arc::new(Model::default());
        registry.register(ProviderEntry {
            id: "test".into(),
            kind: "anthropic".into(),
            base_url: "".into(),
            models: vec!["one".into(), "two".into()],
            has_key: true,
            provider: Some(model.clone()),
        });
        let bindings = [Tier::Low, Tier::Med, Tier::High, Tier::XHigh]
            .into_iter()
            .map(|tier| TierBindingInfo {
                tier,
                primary: TierBindingTarget {
                    provider_id: ProviderId::new("test"),
                    model_id: "one".into(),
                    default_thinking: ThinkingLevel::Medium,
                },
                fallback: None,
            })
            .collect();
        let service = Arc::new(RuntimeService::new(store, dispatcher, registry, bindings).unwrap());
        let auth = auth::Auth::new(service.store.clone());
        let key = auth::load_or_create_key(&dir.path().join("auth")).unwrap();
        auth.bootstrap(&key, auth::now_ms()).unwrap();
        let admin = auth.by_token(&key, auth::now_ms()).unwrap();
        let restarts = Restarts::default();
        let path = dir.path().to_owned();
        let owned = if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let mut tests = FIXTURE_TESTS.lock().unwrap();
            let Some(resources) = tests.get_mut(&runtime.id()) else {
                drop(tests);
                panic!("async tests with Fixture must use #[harness_fixture_test::test]");
            };
            resources.push(FixtureResources { service: Arc::clone(&service), restarts: Arc::clone(&restarts), dir });
            None
        } else {
            Some(dir)
        };
        Self { service, model, admin, restarts, _dir: FixtureDir { path, owned } }
    }
    pub(super) fn create(&self) -> String {
        self.service.session_create(&self.admin, command("create", json!({"workspace_id": "isolated"}))).unwrap()
            ["session_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    pub(super) fn restart(&self) -> Arc<RuntimeService> {
        let svc = Arc::new(
            RuntimeService::new(
                self.service.store.clone(),
                self.service.dispatcher.clone(),
                self.service.registry.clone(),
                self.service.default_bindings.lock().unwrap().clone(),
            )
            .unwrap(),
        );
        self.restarts.lock().unwrap().push(Arc::clone(&svc));
        svc
    }
    pub(super) fn events(&self, sid: &str, kind: &str) -> Vec<Value> {
        let events:Vec<Value>=self.service.store.read_with(|c| {
            let mut q=c.prepare("SELECT payload_json,seq FROM event WHERE stream_id=?1 AND type=?2 ORDER BY seq")?;
            let rows=q.query_map((sid,kind),|r|Ok((r.get::<_,String>(0)?,r.get::<_,u64>(1)?)))?;
            Ok(rows.map(|r| {let (payload,seq)=r.unwrap();json!({"stream_id":sid,"type":kind,"seq":seq.to_string(),"data":serde_json::from_str::<Value>(&payload).unwrap()})}).collect())
        }).unwrap();
        events
            .into_iter()
            .map(|mut event| {
                self.service.dispatcher.project_event(&mut event).unwrap();
                event["data"].take()
            })
            .collect()
    }
    pub(super) fn seq(&self, sid: &str) -> String {
        self.service
            .store
            .read_with(|c| Ok(c.query_row("SELECT last_seq FROM stream WHERE id=?1", [sid], |r| r.get::<_, i64>(0))?))
            .unwrap()
            .to_string()
    }
    pub(super) async fn finalized(&self, sid: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                // run.finished 是回合的最后一个事件（收尾屏障），等它到齐再返回，避免与后续断言竞争。
                // run.finished is the last event of a turn (finalization fence); wait for it so later assertions do not race.
                if let Some(event) = self
                    .events(sid, "message.finalized")
                    .iter()
                    .rev()
                    .find(|e| e["role"] == "assistant" && e["text"].as_str().is_some())
                {
                    if self.events(sid, "run.finished").len() >= self.events(sid, "run.started").len() {
                        break event.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }
}
#[test]
fn fixture_teardown_joins_detached_store_holder_before_removing_directory() {
    struct StoreHolder {
        _store: Store,
        path: PathBuf,
        released_before_cleanup: Arc<AtomicBool>,
    }
    impl Drop for StoreHolder {
        fn drop(&mut self) {
            self.released_before_cleanup.store(self.path.exists(), Ordering::SeqCst);
        }
    }
    for (multi, paused) in [(false, true), (true, false)] {
        let (path, released) = run_fixture_test(multi, multi.then_some(2), paused, async {
            let f = Fixture::new();
            f.create();
            let path = f._dir.path().to_owned();
            let released = Arc::new(AtomicBool::new(false));
            let holder = StoreHolder {
                _store: f.service.store.clone(),
                path: path.clone(),
                released_before_cleanup: released.clone(),
            };
            let (tx, rx) = oneshot::channel();
            tokio::spawn(async move {
                tx.send(()).unwrap();
                std::future::pending::<()>().await;
                drop(holder);
            });
            rx.await.unwrap();
            if paused {
                let now = tokio::time::Instant::now();
                tokio::time::advance(Duration::from_secs(1)).await;
                assert_eq!(now.elapsed(), Duration::from_secs(1));
            }
            (path, released)
        });
        assert!(released.load(Ordering::SeqCst), "a detached Store must drop before its directory");
        assert!(!path.exists(), "runtime fixture did not remove its directory");
    }
}
#[test]
fn fixture_teardown_preserves_the_body_panic_and_deletes_directory() {
    let mut path = None;
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_fixture_test(false, None, false, async {
            let f = Fixture::new();
            f.create();
            path = Some(f._dir.path().to_owned());
            panic!("synthetic fixture test assertion");
        });
    }))
    .unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"synthetic fixture test assertion"));
    assert!(!path.unwrap().exists());
}
pub(super) fn command(id: &str, mut value: Value) -> Value {
    value["command"] = json!({"id": id, "created_at_ms": auth::now_ms()});
    value
}

/// Waits for something that has to happen. The limit only ends a test that hangs.
pub(super) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let limit = std::time::Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(std::time::Instant::now() < limit, "still waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
