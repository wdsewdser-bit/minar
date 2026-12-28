//! The fixture of the runtime tests: a service with a store of its own and a scripted model.

use super::*;
use harness_providers::{BoxFuture as ProviderFuture, ModelStream as ProviderStream};
use harness_store::StoreConfig;
use harness_types::WireRequest;
use std::{collections::VecDeque, sync::atomic::AtomicUsize};
#[derive(Default)]
pub(super) struct Model {
    pub(super) requests: Mutex<Vec<PreparedRequest>>,
    pub(super) started_requests: Mutex<Vec<String>>,
    pub(super) scripts: Mutex<VecDeque<Vec<ModelEvent>>>,
    pub(super) failure: Mutex<Option<ProviderError>>,
    pub(super) failure_after_script: Mutex<Option<ProviderError>>,
    pub(super) pause_after_first: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// How many streams have paused so far. The runtime has taken their first event.
    pub(super) paused_streams: Arc<AtomicUsize>,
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
            without_pictures: None,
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
        let gate = self.pause_after_first.lock().unwrap().take().map(|gate| (gate, self.paused_streams.clone()));
        Box::pin(async move {
            let stream =
                futures_util::stream::unfold((events, gate, false), |(mut events, gate, yielded)| async move {
                    if yielded {
                        if let Some((gate, paused)) = &gate {
                            paused.fetch_add(1, Ordering::SeqCst);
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
/// The result of a tool as the tool wrote it. The model also reads the number of the call, on the last line.
pub(crate) fn without_number(shown: &str) -> &str {
    let (result, number) = shown.rsplit_once("\n[#").expect("the number of the call");
    assert!(number.strip_suffix(']').is_some_and(|n| n.parse::<u64>().is_ok()), "{shown}");
    result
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
            remove_dir(dir).err().map(|error| format!("{path:?}: {error}"))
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
/// Decisions that wait for their answer: the keys come from the environment of the test process, never from the ones that
/// the user has stored, and the limit of a request only finds a hang.
pub(super) fn patient(decisions: &harness_providers::decision::DecisionBackend) {
    decisions.set_key_source(Arc::new(harness_providers::decision::DecisionConfig::process_keys));
    decisions.set_request_limit(Duration::from_secs(60));
}
/// Removes the folder of a test. A child process that was told to end keeps its files open until it is gone, which takes
/// a while on a busy machine. Anything that holds them longer than that is a leak.
fn remove_dir(dir: tempfile::TempDir) -> std::io::Result<()> {
    let path = dir.keep();
    let end = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match std::fs::remove_dir_all(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound && std::time::Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => return Ok(()),
        }
    }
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
            if let Err(error) = remove_dir(dir) {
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
/// The command of a service: it prints a line and stays.
pub(super) const SERVE: &str =
    if cfg!(windows) { "echo ready && ping -n 60 127.0.0.1 >nul" } else { "echo ready && sleep 60" };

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
        patient(&registry.decision);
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
    /// Calls the tool `subagent` the way the model of `parent` does.
    pub(super) async fn subagent(&self, parent: &str, input: Value) -> ToolExecResult {
        self.service.ensure_session(parent).unwrap();
        let runner = self.service.sessions.lock().unwrap()[parent].session_tool_runner.clone();
        let (call, origin) = (CallId::new(auth::random_secret().unwrap()), Some(RunId::new("test-origin")));
        runner.dispatch_subagent(call, input, CancellationToken::new(), origin).await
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
    /// `deploy_hot` stops the turn that calls it before its next request, as the keeper makes it do, and deploys nothing.
    pub(super) fn arm_on_deploy(&self, deploy: u64) {
        let service = Arc::downgrade(&self.service);
        self.service.registry.bridge_mcp().set_hot_deployer(move |sid, _| {
            let service = service.clone();
            Box::pin(async move {
                service.upgrade().unwrap().hot_arm_session(&sid, deploy).await?;
                Ok(json!({"ok": true, "status": "queued", "deploy_id": deploy}))
            })
        });
    }
    /// The process that takes over in a hot switch: made from the same store, before it takes anything. `register` gives it
    /// its providers.
    pub(super) fn successor(&self, register: impl FnOnce(&ProviderRegistry)) -> Arc<RuntimeService> {
        let old = &self.service;
        let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
        let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
        registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
        register(&registry);
        let bindings = old.default_bindings.lock().unwrap().clone();
        let new = Arc::new(RuntimeService::assemble_pre_resume(old.store.clone(), dispatcher, registry, bindings));
        self.restarts.lock().unwrap().push(Arc::clone(&new));
        new
    }
    /// Hands everything that runs over to a successor. The turns wait there for `hot_resume_native`.
    pub(super) async fn hand_over(&self, deploy: u64, register: impl FnOnce(&ProviderRegistry)) -> Arc<RuntimeService> {
        let manifest = self.service.hot_fence_manifest(deploy, &crate::HotWriteGate::default()).await.unwrap();
        self.service.hot_commit_detach(deploy, &manifest).await.unwrap();
        let new = self.successor(register);
        new.hot_bind_manifest(&manifest).await.unwrap();
        new.hot_attach_after_go(&manifest).await.unwrap();
        new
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
    /// The last answer, once its turn is over.
    pub(super) async fn finalized(&self, sid: &str) -> Value {
        let answered = |event: &Value| event["role"] == "assistant" && event["text"].as_str().is_some();
        self.until("the answer of a finished turn", || {
            // run.finished is the last event of a turn. Before it, more events could come between two assertions.
            let over = self.events(sid, "run.finished").len() >= self.events(sid, "run.started").len();
            over.then(|| self.events(sid, "message.finalized").into_iter().rfind(answered)).flatten()
        })
        .await
    }
    /// Waits until the session has finished `count` turns since it was created.
    #[track_caller]
    pub(super) fn runs_finish<'a>(&'a self, sid: &'a str, count: usize) -> impl std::future::Future<Output = ()> + 'a {
        self.until("the end of a turn", move || self.events(sid, "run.finished").len() >= count)
    }
    /// Waits until nobody works for the session any more. Only then may it be changed: a turn that a notice started
    /// stores its last event a moment before that.
    #[track_caller]
    pub(super) fn at_rest<'a>(&'a self, sid: &'a str) -> impl std::future::Future<Output = ()> + 'a {
        self.until("the session at rest", move || !self.service.pending_submissions.lock().unwrap().contains_key(sid))
    }
    /// Like the function `until`. A failure also shows the last events of every session.
    #[track_caller]
    pub(super) fn until<'a, T: Awaited + 'a>(
        &'a self,
        what: &'a str,
        ready: impl FnMut() -> T + 'a,
    ) -> impl std::future::Future<Output = T::Value> + 'a {
        until_or(what, ready, || self.last_events())
    }
    fn last_events(&self) -> String {
        let last = "SELECT group_concat(line, ' <- ') FROM (SELECT type || substr(payload_json, 1, 120) AS line
            FROM event WHERE stream_id = session.id ORDER BY seq DESC LIMIT 8)";
        let sessions = self.service.store.read_with(|conn| {
            let mut query = conn.prepare(&format!("SELECT id, state, ({last}) FROM session"))?;
            let line = |row: &rusqlite::Row| {
                let (id, state, events): (String, String, Option<String>) = (row.get(0)?, row.get(1)?, row.get(2)?);
                Ok(format!("\n{id} {state}: {}", events.unwrap_or_default()))
            };
            let lines = query.query_map([], line)?.collect::<rusqlite::Result<String>>();
            Ok(lines?)
        });
        sessions.unwrap()
    }
}
/// Makes the session the owner of an Ultra team with one card, which the session "author" holds.
pub(super) fn seed_card(f: &Fixture, root: &str) {
    let root = root.to_owned();
    f.service.store.write_with(move |tx, _| {
        tx.execute("UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json('true')) WHERE id=?1",[&root])?;
        tx.execute("INSERT INTO stream(id,kind,last_seq) VALUES ('author','session',0)",[])?;
        tx.execute("INSERT INTO session(id,workspace_id,parent_session_id,title,backend_id,model_id,features_json,policy_json,settings_json,state,created_at_ms,updated_at_ms)
          SELECT 'author',workspace_id,id,'fixture','fixture','fixture','{}','{}','{}','idle',0,0 FROM session WHERE id=?1",[&root])?;
        harness_store::job_notifications::BackgroundSubagentJob {
            id:"author-job".into(), parent:root, child:"author".into(), call:"dispatch".into(), origin_run:"board".into(),
            team:Some(harness_store::team::TeamCardSpec { task:"Review synthetic interface".into(), needs:None, acceptance:None }),
        }.insert(tx,1)?;
        Ok(())
    }).unwrap();
}
/// The author of the [card](seed_card) asks its owner something.
pub(super) fn ask(f: &Fixture, root: &str, text: &str) {
    let root = root.to_owned();
    let text = text.to_owned();
    f.service.store.write_with(move |tx, _| harness_store::team::ask(tx, "author", "author", &root, &text)).unwrap();
}
/// Whether the model of a session has read everything that its team wrote to it.
pub(super) fn has_read_all(f: &Fixture, sid: &str) -> bool {
    f.service.store.read_with(|db| harness_store::team::offer(db, sid)).unwrap().is_none()
}
/// What a test waits for: a condition, or a value that is there at some point.
pub(super) trait Awaited {
    type Value;
    fn value(self) -> Option<Self::Value>;
}
impl Awaited for bool {
    type Value = ();
    fn value(self) -> Option<()> {
        self.then_some(())
    }
}
impl<T> Awaited for Option<T> {
    type Value = T;
    fn value(self) -> Option<T> {
        self
    }
}
/// Waits for something that has to happen. The limit only ends a test that hangs, so it is long, and it counts
/// real time even where the clock of the runtime stands still.
#[track_caller]
pub(super) fn until<'a, T: Awaited + 'a>(
    what: &'a str,
    ready: impl FnMut() -> T + 'a,
) -> impl std::future::Future<Output = T::Value> + 'a {
    until_or(what, ready, String::new)
}
#[track_caller]
fn until_or<'a, T: Awaited + 'a>(
    what: &'a str,
    mut ready: impl FnMut() -> T + 'a,
    state: impl Fn() -> String + 'a,
) -> impl std::future::Future<Output = T::Value> + 'a {
    let caller = std::panic::Location::caller();
    async move {
        let limit = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(value) = ready().value() {
                return value;
            }
            assert!(std::time::Instant::now() < limit, "{caller}: still waiting for {what}{}", state());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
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
/// Whether an answer says that this computer has no browser. The test ends then, but not in CI, where there is one.
pub(super) fn no_browser(answer: &str) -> bool {
    let missing = answer.contains("System Edge/Chrome not found");
    assert!(!missing || std::env::var_os("CI").is_none(), "{answer}");
    if missing {
        eprintln!("skipped: this computer has no browser");
    }
    missing
}

/// A child with one finished run, as older versions stored it that ran it outside of the shared runtime: its row has no
/// settings of that runtime, and its stream has the run and two messages.
pub(super) struct OldChild<'a> {
    pub provider: &'a str,
    pub kind: &'a str,
    pub model: &'a str,
    pub brief: &'a str,
    pub report: &'a str,
    /// The conversation of its command line client.
    pub native: Option<&'a str>,
}

impl OldChild<'_> {
    pub(super) async fn insert(&self, f: &Fixture, parent: &str, id: &str) {
        let (dispatcher, store) = (&f.service.dispatcher, &f.service.store);
        let (run_id, now) = (format!("{id}-run-1"), auth::now_ms());
        let run = sessions::ChildRun {
            provider: self.provider,
            model: self.model,
            tier: Tier::Med,
            thinking: ThinkingLevel::Medium,
            features: &HarnessFeatures::default(),
            limits: subagent::api::ChildSettings { readonly: true, max_rollovers: 0, channel: None },
            job: None,
        };
        let meta = sessions::ChildSessionMeta {
            name_base: "old-bridge",
            task_summary: "Old direct body",
            call_id: "old-direct-call",
            trigger: "manual",
            trigger_reason: None,
            brief: self.brief,
            readonly: true,
            automatic: false,
        };
        sessions::insert_child_session(dispatcher, parent, id, run, meta, None).unwrap();
        let old_row = "UPDATE session SET
            settings_json=json_set(json_remove(settings_json,'$.api_child'),'$.child_mode','bridge') WHERE id=?1";
        let row = id.to_owned();
        store.write_with(move |tx, _| Ok(tx.execute(old_row, [&row])?)).unwrap();

        let record = |kind: &str, run: Option<&str>, payload: Value| {
            commit_event(dispatcher, id, kind, run, payload, None, now).unwrap();
        };
        let message = |message_id: String, role: &str, text: &str| {
            let blob = store.put_blob(text.as_bytes(), "text/plain").unwrap();
            json!({"message_id":message_id, "role":role, "content_ref":blob, "text":text, "extracted_notes":[],
                "finish":"stop", "complete":true})
        };
        record("message.finalized", None, message(format!("umsg_{id}"), "user", self.brief));
        let started = json!({"run_id":run_id, "input_ids":[], "epoch_id":"ep-1", "tier":"med", "backend":self.provider,
            "model":self.model, "thinking":"medium"});
        record("run.started", Some(&run_id), started);
        record("message.finalized", Some(&run_id), message(format!("msg_{run_id}"), "assistant", self.report));
        let ended = json!({"run_id":run_id, "status":"succeeded", "reason":"completed", "pending_input_ids":[]});
        persistence::commit_run_finished(dispatcher, id, &run_id, ended, now).unwrap();
        let replay = reconstruct_session_context_from_events(store, &SessionId::new(id)).unwrap();
        assert!(replay.completed_turns > 0 || !replay.window_messages.is_empty(), "nothing of the old run can be read");
        if let Some(native) = self.native {
            let (store, session_id, backend_kind) = (store.clone(), id.to_owned(), self.kind.to_owned());
            let sink = BackendCheckpointSink { store, session_id, backend_kind };
            assert!(sink.save_native_ref(native, &run_id).await);
        }
    }
}

pub(super) fn command(id: &str, mut value: Value) -> Value {
    value["command"] = json!({"id": id, "created_at_ms": auth::now_ms()});
    value
}
