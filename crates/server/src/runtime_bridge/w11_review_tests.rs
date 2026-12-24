use super::*;
use harness_providers::{
    AgyBridge, AgyBridgeConfig, AgyCommandRunner, BoxFuture as ProviderFuture, ModelStream as ProviderStream,
    SpawnedAgyTurn,
};
use harness_store::StoreConfig;
use harness_types::WireRequest;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Model {
    pub(super) requests: Mutex<Vec<PreparedRequest>>,
    pub(super) started_requests: Mutex<Vec<String>>,
    pub(super) scripts: Mutex<VecDeque<Vec<ModelEvent>>>,
    failure: Mutex<Option<ProviderError>>,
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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_is_a_durable_api_system_suffix_without_routing_changes() {
    use harness_context::sandwich::{ultra_system_suffix, ULTRA_ORCHESTRATION_RULES};
    let expected_suffix = ultra_system_suffix();

    let f = Fixture::new();
    let sid = f.create();
    let get = |service: &RuntimeService| service.session_get(json!({"session_id":sid})).unwrap();
    assert_eq!(get(&f.service)["summary"]["ultra"], false);
    let submit = |service: Arc<RuntimeService>, n| {
        let f = &f;
        let sid = &sid;
        async move {
            f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: format!("reply {n}") }]);
            service
                .turn_send(
                    &f.admin,
                    command(
                        &format!("ultra-turn-{n}"),
                        json!({
                            "session_id": sid, "skip_prefetch": true, "content": [{"type":"text", "text":"task"}]
                        }),
                    ),
                )
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(30), async {
                while f.events(sid, "run.finished").len() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            f.model.requests.lock().unwrap().last().unwrap().clone()
        }
    };
    let update = |service: Arc<RuntimeService>, id: &str, patch: Value| {
        let params = command(id, json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":patch}));
        let admin = &f.admin;
        async move { service.session_update(admin, params).await }
    };

    let off = submit(f.service.clone(), 1).await;
    assert!(!off
        .system_layers
        .iter()
        .any(|layer| layer.contains(ULTRA_ORCHESTRATION_RULES) || layer.contains("Ultra 模式 · 审查视角库")));
    assert!(update(f.service.clone(), "ultra-invalid", json!({"ultra":"true"})).await.is_err());
    update(f.service.clone(), "ultra-on", json!({"ultra":true})).await.unwrap();
    assert_eq!(f.events(&sid, "session.changed").last().unwrap()["patch"], json!({"ultra":true}));
    let on = submit(f.service.clone(), 2).await;
    // The prompt's tool list names the added team tool; nothing else in the prefix may change.
    let without_team = |layers: &[String]| {
        let mut layers = layers.to_vec();
        assert!(layers[0].contains(", team]"));
        layers[0] = layers[0].replacen(", team]", "]", 1);
        layers
    };
    assert_eq!(without_team(&on.system_layers[..off.system_layers.len()]), off.system_layers);
    assert_eq!(&on.system_layers[off.system_layers.len()..], &[expected_suffix.as_str()]);
    assert!(on.system_layers.last().unwrap().contains("Ultra 模式 · 审查视角库"));
    assert_eq!(
        (&on.provider_id, &on.model_id, on.thinking, on.tier),
        (&off.provider_id, &off.model_id, off.thinking, off.tier)
    );
    // Native Ultra can start a board immediately if the main tier is bound to an API.
    // Its catalog changes only by the team tool and the two fresh-dispatch fields.
    let mut stripped = on.tools_schema.clone();
    let tools = stripped["tools"].as_array_mut().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "team"));
    tools.retain(|t| t["name"] != "team");
    let subagent = tools.iter_mut().find(|t| t["name"] == "subagent").unwrap();
    let fields = subagent["parameters"]["properties"].as_object_mut().unwrap();
    for name in ["kind", "team_card"] {
        assert!(fields.remove(name).is_some());
    }
    assert_eq!(stripped, off.tools_schema);
    let again = submit(f.service.clone(), 3).await;
    assert_eq!(again.system_layers, on.system_layers);
    assert_eq!(again.tools_schema, on.tools_schema);

    // A regular settings write must not discard Ultra when it replaces the model selector JSON.
    update(f.service.clone(), "ultra-rename", json!({"title":"Ultra regression"})).await.unwrap();
    update(f.service.clone(), "ultra-thinking", json!({"thinking":"high"})).await.unwrap();
    f.service.shutdown().await;
    let restarted = f.restart();
    assert_eq!(get(&restarted)["summary"]["ultra"], true);
    let directory = restarted.session_list(json!({})).unwrap();
    assert_eq!(directory["items"][0]["session_id"], sid);
    assert_eq!(directory["items"][0]["ultra"], true);
    let after_restart = submit(restarted.clone(), 4).await;
    assert_eq!(after_restart.system_layers.last().map(String::as_str), Some(expected_suffix.as_str()));
    update(restarted.clone(), "ultra-off", json!({"ultra":false})).await.unwrap();
    let disabled = submit(restarted.clone(), 5).await;
    assert_eq!(
        disabled.system_layers,
        without_team(&after_restart.system_layers[..after_restart.system_layers.len() - 1])
    );
    assert_eq!(disabled.tools_schema, off.tools_schema);
    assert_eq!(get(&restarted)["summary"]["ultra"], false);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn ultra_rules_follow_the_switch_on_a_resumed_prefix_on_every_channel() {
    let suffix = harness_context::sandwich::ultra_system_suffix();
    let rules = suffix.as_str();
    let f = Fixture::new();
    let sid = f.create();
    let request = |layers: Vec<String>| PreparedRequest {
        session_id: SessionId::new(&sid),
        run_id: RunId::new("r"),
        step_id: StepId::new("s"),
        provider_id: ProviderId::new("claude"),
        model_id: "m".into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Low,
        quota_bucket_id: QuotaBucketId::new("q"),
        system_layers: layers,
        messages: Vec::new(),
        tools_schema: json!([]),
        max_output_tokens: 16,
    };
    let set = |on: &str| {
        let (sid, on) = (sid.clone(), on.to_owned());
        f.service
            .store
            .write_with(move |tx, _| {
                tx.execute(
                    "UPDATE session SET settings_json=json_set(settings_json,'$.ultra',json(?1)) WHERE id=?2",
                    (on, sid),
                )?;
                Ok(())
            })
            .unwrap();
    };
    set("true");
    // A handoff prefix saved while Ultra was on already carries the rules.
    let saved = format!("base\n\n{rules}");
    let mut on = request(vec![saved.clone()]);
    provider_backend::append_ultra_rules(&mut on, Some(&f.service.store));
    assert_eq!(on.system_layers, ["base".to_owned(), rules.to_owned()]);
    assert_eq!(on.system_layers.join("\n\n"), saved);
    set("false");
    let mut off = request(vec![saved]);
    provider_backend::append_ultra_rules(&mut off, Some(&f.service.store));
    assert_eq!(off.system_layers, ["base".to_owned()]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_watermarks_do_not_prompt_or_emit_advice_before_or_after_restart() {
    use harness_types::TokenUsage;
    let f = Fixture::new();
    f.service
        .provider_set_context_window(&f.admin, json!({"provider_id":"test","context_window":216_000}))
        .await
        .unwrap();
    let sid = f.create();
    // Cross both soft watermarks, including repeated measurements.
    for (i, tokens) in [90_000, 90_000, 130_000, 130_000].into_iter().enumerate() {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "checkpoint".into() },
            ModelEvent::Usage { usage: TokenUsage { input_tokens: tokens, ..Default::default() } },
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("advice-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let advice = f.events(&sid, "context.handoff_advised");
        assert!(advice.is_empty());
    }
    let requests = f.model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    for pair in requests.windows(2) {
        assert_soft_watermarks_leave_request_unchanged(&pair[0], &pair[1]);
    }
    let epoch_id =
        reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap().tower_state.epoch_id;
    append_internal_event(&f.service.dispatcher, &sid, "context.handoff_advised", None,
        json!({"epoch_id":epoch_id,"level":"urge","current_usage_tokens":130_000,"effective_limit":180_000,"message":"Legacy advice must never reach the model"}), None, auth::now_ms()).unwrap();
    let restart = f.restart();
    f.model.scripts.lock().unwrap().push_back(vec![
        ModelEvent::TextDelta { text: "after restart".into() },
        ModelEvent::Usage { usage: TokenUsage { input_tokens: 130_000, ..Default::default() } },
    ]);
    restart
        .turn_send(
            &f.admin,
            command(
                "advice-restart",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "context.handoff_advised").len(), 1, "only the seeded legacy event remains");
    let requests = f.model.requests.lock().unwrap();
    assert_soft_watermarks_leave_request_unchanged(&requests[3], &requests[4]);
    assert!(!serde_json::to_string(&requests[4]).unwrap().contains("Legacy advice must never reach the model"));
}

// 核对提供商 prepare 实收请求，而不是仅检查组装器内部状态。
// Check requests actually received by provider.prepare, not just assembler state.
fn assert_soft_watermarks_leave_request_unchanged(previous: &PreparedRequest, current: &PreparedRequest) {
    assert_eq!(previous.system_layers, current.system_layers);
    assert_eq!(previous.tools_schema, current.tools_schema);
    let message_bytes = |messages: &[Message]| {
        serde_json::to_vec(
            &messages
                .iter()
                .map(|m| json!({"role":m.role,"blocks":m.blocks,"native_items":m.native_items}))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    assert_eq!(message_bytes(&previous.messages), message_bytes(&current.messages[..previous.messages.len()]));
    let last = current.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert!(matches!(&last.blocks[..], [Block::Text { text }] if text == "continue"));
    for wire in [
        harness_providers::anthropic::build_anthropic_payload(current, &Default::default()).unwrap(),
        harness_providers::responses::build_responses_payload(current, &Default::default()).unwrap(),
        harness_providers::chat_completions::build_chat_completions_payload(current, &Default::default()).unwrap(),
    ] {
        let wire = wire.to_string();
        assert!(!wire.contains("Context hint:") && !wire.contains("Context urge:"));
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn soft_watermarks_stay_silent_in_a_fresh_epoch_after_restart() {
    let f = Fixture::new();
    f.service
        .provider_set_context_window(&f.admin, json!({"provider_id":"test","context_window":216_000}))
        .await
        .unwrap();
    let sid = f.create();
    // Cross the soft watermarks, manually switch, then restart in the fresh epoch.
    for (i, tokens) in [90_000, 130_000].into_iter().enumerate() {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "checkpoint".into() },
            ModelEvent::Usage { usage: harness_types::TokenUsage { input_tokens: tokens, ..Default::default() } },
        ]);
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("epoch-one-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    assert!(f.events(&sid, "context.handoff_advised").is_empty());
    let old_epoch =
        reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap().tower_state.epoch_id;
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("new-epoch", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"})),
        )
        .await
        .unwrap();
    let replayed = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
    assert_ne!(replayed.tower_state.epoch_id, old_epoch);
    assert_eq!(replayed.tower_state.handoff_advice_level, 0);
    assert!(replayed.tower_state.handoff_advice_prompt.is_none());
    let restart = f.restart();
    for (i, tokens) in [90_000, 90_000, 130_000, 130_000].into_iter().enumerate() {
        f.model.scripts.lock().unwrap().push_back(vec![
            ModelEvent::TextDelta { text: "after restart".into() },
            ModelEvent::Usage { usage: harness_types::TokenUsage { input_tokens: tokens, ..Default::default() } },
        ]);
        restart
            .turn_send(
                &f.admin,
                command(
                    &format!("epoch-two-{i}"),
                    json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
                ),
            )
            .await
            .unwrap();
        f.finalized(&sid).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() < i + 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(f.events(&sid, "context.handoff_advised").is_empty());
        let state = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
        assert_eq!(state.tower_state.handoff_advice_level, 0);
        assert!(state.tower_state.handoff_advice_prompt.is_none());
    }
    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 6);
    for pair in requests[2..].windows(2) {
        assert_soft_watermarks_leave_request_unchanged(&pair[0], &pair[1]);
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_handoff_advice_replay_keeps_only_epoch_scoped_status() {
    for source in ["activation", "checkpoint", "malformed", "missing"] {
        let f = Fixture::new();
        let sid = f.create();
        let append = |kind: &str, payload: Value| {
            if kind != "run.started" {
                serde_json::from_value::<PersistentEvent>(json!({"type":kind,"data":payload})).unwrap();
            }
            append_internal_event(&f.service.dispatcher, &sid, kind, None, payload, None, auth::now_ms()).unwrap();
        };
        let advice = |epoch: &str, level: &str| {
            append(
                "context.handoff_advised",
                json!({"epoch_id":epoch,"level":level,"current_usage_tokens":130_000,"effective_limit":180_000,"message":format!("{epoch}-{level}")}),
            )
        };
        let replay =
            || reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap().tower_state;
        advice("epoch-1", "urge");
        assert_eq!(replay().handoff_advice_level, 2);
        let bytes = if source == "malformed" {
            b"not a spec".to_vec()
        } else {
            serde_json::to_vec(&json!({"epoch_no":2,"epoch_id":"epoch-2","reason":"skeletal_handoff"})).unwrap()
        };
        let spec = if source == "missing" {
            harness_types::BlobRef::from_bytes(&bytes, "application/json")
        } else {
            f.service.store.put_blob(&bytes, "application/json").unwrap()
        };
        let apply_spec = || {
            if source == "checkpoint" {
                append(
                    "checkpoint.sealed",
                    json!({"checkpoint_id":"scope-cp","through_seq":0,"context_hash":spec.blake3,"file_change_cut":"0","is_tx_start":false}),
                );
            } else {
                append(
                    "context.activated",
                    json!({"epoch_id":"epoch-2","reason":"skeletal_handoff","context_spec_ref":spec}),
                );
            }
        };
        apply_spec();
        let state = replay();
        assert_eq!(state.epoch_id.as_str(), "epoch-2", "{source}");
        assert_eq!(state.handoff_advice_level, 0, "{source}");
        assert!(state.handoff_advice_prompt.is_none(), "{source}");
        // 迟到的旧窗口事件不能恢复旧去重级别；同窗口规格也不能清掉已发建议。
        // Late old-epoch events cannot restore old dedupe; same-epoch specs cannot clear emitted advice.
        advice("epoch-1", "urge");
        assert_eq!(replay().handoff_advice_level, 0);
        advice("epoch-2", "hint");
        apply_spec();
        assert_eq!(replay().handoff_advice_level, 1);
        assert!(replay().handoff_advice_prompt.is_none());
        append("run.started", json!({}));
        apply_spec();
        assert_eq!(replay().handoff_advice_level, 1);
        assert!(replay().handoff_advice_prompt.is_none());
        advice("epoch-2", "urge");
        assert_eq!(replay().handoff_advice_level, 2);
        assert!(replay().handoff_advice_prompt.is_none());
    }
}

pub(super) fn command(id: &str, mut value: Value) -> Value {
    value["command"] = json!({"id": id, "created_at_ms": auth::now_ms()});
    value
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_restore_has_one_actor_and_unique_run_ids() {
    let f = Fixture::new();
    let sid = f.create();
    append_internal_event(
        &f.service.dispatcher,
        &sid,
        "run.started",
        Some(&format!("{sid}-run-8")),
        json!({}),
        None,
        auth::now_ms(),
    )
    .unwrap();
    let restored = f.restart();
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let mut jobs = Vec::new();
    for _ in 0..8 {
        let service = restored.clone();
        let sid = sid.clone();
        let barrier = barrier.clone();
        jobs.push(tokio::task::spawn_blocking(move || {
            barrier.wait();
            service.ensure_session(&sid).unwrap()
        }));
    }
    let mut turns = Vec::new();
    for job in jobs {
        let handle = job.await.unwrap();
        turns.push(tokio::spawn(async move {
            handle.submit_turn(TurnRequest::new("hello")).await.unwrap().run_id.to_string()
        }));
    }
    let mut ids = BTreeSet::new();
    for turn in turns {
        assert!(ids.insert(turn.await.unwrap()));
    }
    assert_eq!(ids.len(), 8);
    for n in 9..17 {
        assert!(ids.contains(&format!("{sid}-run-{n}")));
    }
    assert_eq!(restored.sessions.lock().unwrap().len(), 1);
}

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
async fn approval_deadline_matches_event_and_cancellation_is_retained() {
    let now_ms = auth::now_ms();
    let clock = Arc::new(harness_types::ManualClock::new(now_ms));
    let f = Fixture::with_clock(clock.clone());
    let sid = f.create();
    let (pid, rx, deadline) = f.service.permissions.request_permission(&sid, "call", "write", json!(["a"])).unwrap();
    let expires = f.events(&sid, "permission.requested")[0]["expires_at_ms"].as_i64().unwrap();
    assert_eq!(expires, now_ms + 300_000);
    assert_eq!(
        deadline.saturating_duration_since(harness_runtime::clock_util::now(clock.as_ref())),
        Duration::from_secs(300),
    );
    f.service.permissions.reply(&f.admin, &pid, PermissionDecisionKind::Once).unwrap();
    assert_eq!(rx.await.unwrap(), PermissionDecisionKind::Once);
    let (pid, rx, _) = f.service.permissions.request_permission(&sid, "expired", "write", json!([])).unwrap();
    clock.advance_ms(300_000);
    let reply = f.service.permissions.reply(&f.admin, &pid, PermissionDecisionKind::Always).unwrap();
    assert_eq!(reply["decision"], "reject");
    assert!(rx.await.is_err());
    assert!(!f.service.permissions.has_always_rule(&sid, "write"));

    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let runner = Arc::new(runner);
    let waiting_runner = Arc::clone(&runner);
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task = tokio::spawn(async move {
        waiting_runner
            .execute(CallId::new("waiting"), "write".into(), json!({"path":"cancelled.txt","content":"no"}), token)
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "permission.requested").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    assert!(result.is_error);
    assert!(result.output.contains("CANCELLED"));

    let task = tokio::spawn(async move {
        runner
            .execute(
                CallId::new("timeout"),
                "write".into(),
                json!({"path":"expired.txt","content":"no"}),
                CancellationToken::new(),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "permission.requested").len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    clock.advance_ms(300_000);
    let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    assert!(result.is_error);
    assert!(result.output.contains("PERMISSION_DENIED"));
    assert_eq!(f.events(&sid, "permission.resolved").last().unwrap()["reason"], "timeout");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_always_rule_is_rejected_without_resolving_or_broadening() {
    let f = Fixture::new();
    let sid = f.create();
    let (pid, mut rx, _) = f.service.permissions.request_permission(&sid, "call", "write", json!(["a"])).unwrap();
    for (id, rule) in
        [("resources", json!({"resources":["a"]})), ("expires", json!({"expires_at_ms":auth::now_ms()+5000}))]
    {
        let err = f
            .service
            .permission_reply(&f.admin, command(id, json!({"permission_id":pid,"decision":"always","rule":rule})))
            .unwrap_err();
        assert_eq!(err.code, -32019);
        assert!(!f.service.permissions.has_always_rule(&sid, "write"));
        assert!(matches!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
    }
    f.service.permissions.reply(&f.admin, &pid, PermissionDecisionKind::Reject).unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_cannot_resume_does_not_keep_the_others_parked() {
    let f = Fixture::new();
    for id in ["resume-a", "resume-b"] {
        let sid = f
            .service
            .session_create(
                &f.admin,
                command(
                    id,
                    json!({
                        "workspace_id": id, "policy_id": "auto_approve",
                        "features_override": {"tool_surface_mode":"classic_tools","enable_prefetch":false,
                            "enable_rationale":false,"enable_turn_quota":false}
                    }),
                ),
            )
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        f.service.ensure_session(&sid).unwrap();
    }
    // Release walks this order, so break the first actor and park the one behind it.
    let sessions = f.service.hot_sessions();
    let ((broken_sid, broken, _), (parked_sid, parked, _)) = (&sessions[0], &sessions[1]);
    let stream = Arc::new(tokio::sync::Notify::new());
    *f.model.pause_after_first.lock().unwrap() = Some(stream.clone());
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("look"),
        name: "glob".into(),
        input: json!({"pattern":"*.none"}),
    }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "resume-send",
                json!({
                    "session_id": parked_sid, "content": [{"type":"text","text":"look around"}], "skip_prefetch": true
                }),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.model.started_requests.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        parked.hot_arm_native(71).await.unwrap();
        stream.notify_one();
        while !parked.hot_native_parked(71).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    broken.shutdown().await.unwrap();

    let error = f.service.hot_resume_native(71, None, Some("[部署 71] 已切换到 next。")).await.unwrap_err();
    assert!(error.contains(broken_sid.as_str()), "the failing session is named: {error}");
    f.finalized(parked_sid).await;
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
async fn invalid_evidence_preserves_done_and_blocked_status() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta{text:r#"Answer<note kind="progress" status="done" evidence="change-42">written</note><note kind="progress" status="blocked" evidence="99999">blocked</note>"#.into()}]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "evidence",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"notes"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let notes = f.events(&sid, "note.recorded");
    assert_eq!(notes[0]["status"], "done");
    assert_eq!(notes[1]["status"], "blocked");
    for n in notes {
        assert!(n["evidence_seq"].is_null());
        assert_eq!(n["evidence_status"], "unverified_evidence");
    }
    let states: Vec<String> = f
        .service
        .store
        .read_with(|c| {
            let mut q = c.prepare("SELECT status FROM ledger_note WHERE session_id=?1 ORDER BY rowid")?;
            let rows = q.query_map([&sid], |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(states, vec!["done", "blocked"]);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_note_attributes_do_not_rollback_finalization() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text:
        r#"Answer<note kind="progress" status="completed">kept one</note><note kind="alien" status="whatever">kept two</note>"#.into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "notes",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"notes"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "Answer");
    assert_eq!(finalized["complete"], true);
    assert_eq!(finalized["note_attribute_diagnostics"].as_array().unwrap().len(), 3);
    let notes = f.events(&sid, "note.recorded");
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0]["status"], "done");
    assert_eq!(notes[1]["kind"], "progress");
    assert_eq!(notes[0]["content"], "kept one");
    assert_eq!(notes[1]["content"], "kept two");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_finalization_records_error_and_explicit_terminal() {
    let f = Fixture::new();
    let sid = f.create();
    f.service.store.write_with(|tx, _| { tx.execute_batch("CREATE TEMP TRIGGER reject_finalized BEFORE INSERT ON message WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT,'injected finalization failure'); END;")?; Ok(()) }).unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "kept answer".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "fail-finalize",
                json!({"session_id":sid,"skip_prefetch":true,
        "content":[{"type":"text","text":"fail"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["finish"], "error");
    assert_eq!(finalized["complete"], false);
    assert_eq!(finalized["text"], "kept answer");
    assert_eq!(f.events(&sid, "error.recorded").last().unwrap()["scope"], "message.finalize");
    // 这一轮只留在当前进程的内存里，重启后模型会忘记，所以要告诉用户。
    // The turn now lives only in this process; the user has to know a restart will drop it.
    assert!(f.events(&sid, "provider.warning").iter().any(|w| w["code"] == "TURN_PERSIST_SKIPPED"
        && w["message"].as_str().is_some_and(|m| m.contains("injected finalization failure"))));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn prefetch_disabled_skips_collection_and_large_files_are_bounded() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("small.txt"), "small").unwrap();
    std::fs::File::create(root.join("large.bin")).unwrap().set_len(256 * 1024 * 1024).unwrap();
    let files = collect_prefetch_context(&f.service.store, &sid, &root, &[], true, vec![]).hot_files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "small.txt");
    for (features, skip) in [(HarnessFeatures::vanilla_classic(), false), (HarnessFeatures::ultra_saver(), true)] {
        let result = collect_prefetch_bounded(
            &features,
            skip,
            f.service.store.clone(),
            sid.clone(),
            root.clone(),
            Vec::new(),
            false,
            Vec::new(),
            f.service.prefetch_slots.clone(),
        )
        .await;
        assert!(result.hot_files.is_empty());
        assert!(result.ledger_and_notes.is_empty());
        assert!(result.recent_turns.is_empty());
    }
    let permit = f.service.prefetch_slots.clone().acquire_many_owned(2).await.unwrap();
    let result = collect_prefetch_bounded(
        &HarnessFeatures::ultra_saver(),
        false,
        f.service.store.clone(),
        sid,
        root,
        Vec::new(),
        false,
        Vec::new(),
        f.service.prefetch_slots.clone(),
    )
    .await;
    assert!(result.hot_files.is_empty());
    drop(permit);
}

#[cfg(windows)]
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn turn_cancel_kills_bash_process_tree_and_prevents_later_write() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    f.service
        .session_update(
            &f.admin,
            command(
                "allow-exec",
                json!({"session_id":sid,
        "expected_seq":f.seq(&sid), "patch":{"policy_id":"auto_approve"}}),
            ),
        )
        .await
        .unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("long-bash"), name: "bash".into(),
        input: json!({"shell":"power_shell", "cmd":"$PID | Out-File -Encoding ascii parent.pid; & powershell -NoProfile -NonInteractive -Command '$PID | Out-File -Encoding ascii child.pid; Start-Sleep -Seconds 4; Set-Content late.txt BAD'",
            "timeout_ms":60000, "rationale":"Test cancellation of the complete owning turn process tree"}),
    }]);
    let handle = f.service.ensure_session(&sid).unwrap();
    let turn_handle = handle.clone();
    let task = tokio::spawn(async move { turn_handle.submit_turn(TurnRequest::new("long bash")).await.unwrap() });
    let (parent, child) = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let read_pid =
                |name| std::fs::read_to_string(root.join(name)).ok().and_then(|s| s.trim().parse::<u32>().ok());
            if let (Some(parent), Some(child)) = (read_pid("parent.pid"), read_pid("child.pid")) {
                break (parent, child);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(harness_tools::is_process_alive(parent));
    assert!(harness_tools::is_process_alive(child));
    assert!(handle.cancel_run(RunId::new(format!("{sid}-run-1"))).await.unwrap());
    let result = tokio::time::timeout(Duration::from_secs(30), task).await.unwrap().unwrap();
    assert_eq!(result.status, RunStatus::Cancelled);
    assert!(!harness_tools::is_process_alive(parent));
    assert!(!harness_tools::is_process_alive(child));
    tokio::time::sleep(Duration::from_millis(4200)).await;
    assert!(!root.join("late.txt").exists());
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_ultra_saver_publishes_spec_run_code_with_optional_rationale() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("note.txt"), "SPEC_W12_CONTENT\n").unwrap();

    // 1. Missing rationale still allows a real file read.
    std::fs::write(root.join("optional.txt"), "NO_RATIONALE_READ\n").unwrap();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("rc-no-rat"),
        name: "run_code".into(),
        input: json!({
            "code": "return (await h.read('optional.txt')).content;"
        }),
    }]);
    // 2. Valid rationale -> reads real file via h.read
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::ToolCall {
        call_id: CallId::new("rc-good"),
        name: "run_code".into(),
        input: json!({
            "code": "return (await h.read('note.txt')).content;",
            "rationale": "Read note.txt via run_code h.read to verify real content"
        }),
    }]);
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "done-us".into() }]);

    f.service
        .turn_send(
            &f.admin,
            command(
                "w12-us-1",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"run"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "done-us");

    let reqs = f.model.requests.lock().unwrap().clone();
    assert!(!reqs.is_empty());
    for req in &reqs {
        assert_eq!(req.tools_schema["mode"], "compact_2");
        let tools = req.tools_schema["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 11);
        assert_eq!(tools[0]["name"], "run_code");
        assert_eq!(tools[0]["parameters"]["properties"]["background"]["type"], "boolean");
        assert_eq!(tools[1]["name"], "effort");
        assert_eq!(tools[2]["name"], "subagent");
        assert_eq!(tools[3]["name"], "report_blocker");
        assert_eq!(tools[4]["name"], "report_safety_block");
        assert_eq!(tools[5]["name"], "report");
        assert_eq!(tools[6]["name"], "job");
        assert_eq!(
            tools[7..].iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["context", "ledger_append", "ledger_read", "history"]
        );
    }
    let req_str = serde_json::to_string(&reqs).unwrap();
    assert!(!req_str.contains("MISSING_RATIONALE"));
    assert!(req_str.contains("NO_RATIONALE_READ"));
    assert!(req_str.contains("SPEC_W12_CONTENT"));

    // 3. Disable enable_rationale -> run_code without rationale succeeds
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new({
            let mut feat = HarnessFeatures::ultra_saver();
            feat.enable_rationale = false;
            feat
        })),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(CallId::new("rc-norat"), "run_code".into(), json!({"code": "return 7 * 6;"}), CancellationToken::new())
        .await;
    assert!(!res.is_error, "expected ok without rationale, got: {}", res.output);
    let parsed: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(parsed["value"], 42);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn classic_tools_execute_each_call_with_missing_short_or_supplied_rationale() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    for (i, rationale) in
        [None, Some(""), Some("short"), Some("Append a marker to confirm this call ran.")].into_iter().enumerate()
    {
        let mut args = json!({"cmd":format!("echo marker-{i} >> rationale-count.txt")});
        if let Some(rationale) = rationale {
            args["rationale"] = json!(rationale);
        }
        let name = if i % 2 == 0 { "bash" } else { "h.bash" };
        let result =
            runner.execute(CallId::new(format!("optional-{i}")), name.into(), args, CancellationToken::new()).await;
        assert!(!result.is_error, "{}", result.output);
        let contents = std::fs::read_to_string(root.join("rationale-count.txt")).unwrap();
        assert_eq!(
            contents.lines().map(str::trim).collect::<Vec<_>>(),
            (0..=i).map(|j| format!("marker-{j}")).collect::<Vec<_>>()
        );
    }
    assert!(f.events(&sid, "permission.requested").is_empty());
}

#[test]
fn rationale_is_optional_in_both_tool_surfaces_regardless_of_thinking_strip() {
    for mut features in [HarnessFeatures::ultra_saver(), HarnessFeatures::balanced()] {
        for enabled in [true, false] {
            features.enable_rationale = enabled;
            let schema = harness_types::features::tool_surface_for_features(&features);
            for tool in schema["tools"].as_array().unwrap() {
                let required = tool["parameters"]["required"].as_array().cloned().unwrap_or_default();
                if matches!(tool["name"].as_str(), Some("effort" | "report" | "report_blocker" | "report_safety_block"))
                {
                    assert!(!required.iter().any(|x| x == "rationale"));
                    continue;
                }
                assert!(!required.iter().any(|x| x == "rationale"));
                assert_eq!(tool["parameters"]["properties"]["rationale"]["type"], "string");
                assert!(tool["parameters"]["properties"]["rationale"]["minLength"].is_null());
            }
        }
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_run_code_permission_denied_and_cancel() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("deny_unapproved".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let res_denied = runner
        .execute(
            CallId::new("rc-deny"),
            "run_code".into(),
            json!({
                "code": "await h.write('blocked.txt', 'no'); return 'ok';",
                "rationale": "Attempt unapproved write inside run_code under deny_unapproved policy"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_denied.is_error);
    assert!(res_denied.output.contains("PERMISSION_DENIED"), "expected PERMISSION_DENIED, got: {}", res_denied.output);
    assert!(!root.join("blocked.txt").exists());

    // Cancellation during active run_code terminates cleanly
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
    });
    let res_cancel = runner
        .execute(
            CallId::new("rc-cancel"),
            "run_code".into(),
            json!({
                "code": "await new Promise(() => {});",
                "rationale": "Verify cancellation aborts active run_code and kills node runner"
            }),
            cancel,
        )
        .await;
    assert!(res_cancel.is_error);
    assert!(res_cancel.output.contains("CANCELLED"), "expected CANCELLED, got: {}", res_cancel.output);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_review_timeout_cancels_permission_wait_and_blocks_late_approval() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = Arc::new(SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    ));

    let runner_clone = Arc::clone(&runner);
    let exec_task = tokio::spawn(async move {
        runner_clone
            .execute(
                CallId::new("rc-perm-timeout"),
                "run_code".into(),
                json!({
                    "code": "await h.write('late-approved.txt', 'must-not-exist'); return 'done';",
                    "timeout_ms": 400,
                    "rationale": "Test overall timeout cancelling pending permission before late approval"
                }),
                CancellationToken::new(),
            )
            .await
    });

    // Wait for permission.requested event
    let perm_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let evts = f.events(&sid, "permission.requested");
            if let Some(last) = evts.last() {
                if last["call_id"] == "rc-perm-timeout" {
                    break last["permission_id"].as_str().unwrap().to_owned();
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    // Wait past overall timeout_ms (400ms), then approve
    tokio::time::sleep(Duration::from_millis(600)).await;
    let reply_res = f.service.permissions.reply(&f.admin, &perm_id, PermissionDecisionKind::Once).unwrap();
    assert_eq!(reply_res["status"], "already_resolved");

    let res = exec_task.await.unwrap();
    assert!(res.is_error);
    assert!(
        res.output.contains("TIMEOUT") || res.output.contains("CANCELLED"),
        "expected TIMEOUT/CANCELLED, got: {}",
        res.output
    );
    assert!(!root.join("late-approved.txt").exists());
    assert_eq!(res.applied_file_changes, 0);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_review_unawaited_write_drained_on_approve_reject_and_timeout() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let runner = Arc::new(SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("default".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    ));

    // 1. Approve -> unawaited h.write('a.txt', 'x') completes and is counted in applied_file_changes
    let r1 = Arc::clone(&runner);
    let t1 = tokio::spawn(async move {
        r1.execute(
            CallId::new("rc-unawaited-approve"),
            "run_code".into(),
            json!({
                "code": "h.write('a.txt', 'x'); return 'done';",
                "rationale": "Test unawaited h.write drains and lands when approved"
            }),
            CancellationToken::new(),
        )
        .await
    });
    let perm1 = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(e) =
                f.events(&sid, "permission.requested").into_iter().find(|e| e["call_id"] == "rc-unawaited-approve")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    f.service.permissions.reply(&f.admin, &perm1, PermissionDecisionKind::Once).unwrap();
    let res1 = t1.await.unwrap();
    assert!(!res1.is_error, "expected ok on approve, got: {}", res1.output);
    assert_eq!(res1.applied_file_changes, 1);
    assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "x");
    let v1: Value = serde_json::from_str(&res1.output).unwrap();
    assert_eq!(v1["value"], "done");
    assert_eq!(v1["applied_changes"].as_array().unwrap().len(), 1);

    // 2. Reject -> unawaited h.write('b.txt', 'x') does not write and returns error
    let r2 = Arc::clone(&runner);
    let t2 = tokio::spawn(async move {
        r2.execute(
            CallId::new("rc-unawaited-reject"),
            "run_code".into(),
            json!({
                "code": "h.write('b.txt', 'x'); return 'done';",
                "rationale": "Test unawaited h.write returns error and does not write when rejected"
            }),
            CancellationToken::new(),
        )
        .await
    });
    let perm2 = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(e) =
                f.events(&sid, "permission.requested").into_iter().find(|e| e["call_id"] == "rc-unawaited-reject")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    f.service.permissions.reply(&f.admin, &perm2, PermissionDecisionKind::Reject).unwrap();
    let res2 = t2.await.unwrap();
    assert!(res2.is_error);
    assert_eq!(res2.applied_file_changes, 0);
    assert!(!root.join("b.txt").exists());
    let v2: Value = serde_json::from_str(&res2.output).unwrap();
    assert_eq!(v2["error"]["code"], "PERMISSION_DENIED");

    // 3. Timeout -> unawaited h.write('c.txt', 'x') times out and late approval does not write
    let r3 = Arc::clone(&runner);
    let t3 = tokio::spawn(async move {
        r3.execute(
            CallId::new("rc-unawaited-timeout"),
            "run_code".into(),
            json!({
                "code": "h.write('c.txt', 'x'); return 'done';",
                "timeout_ms": 400,
                "rationale": "Test unawaited h.write cancels on overall timeout and late approval does not write"
            }),
            CancellationToken::new(),
        )
        .await
    });
    let perm3 = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(e) =
                f.events(&sid, "permission.requested").into_iter().find(|e| e["call_id"] == "rc-unawaited-timeout")
            {
                break e["permission_id"].as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let _ = f.service.permissions.reply(&f.admin, &perm3, PermissionDecisionKind::Once);
    let res3 = t3.await.unwrap();
    assert!(res3.is_error);
    assert_eq!(res3.applied_file_changes, 0);
    assert!(!root.join("c.txt").exists());
    assert!(res3.output.contains("TIMEOUT"));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w12_review_failure_preserves_batch_report_preflight_and_structured_error_detail() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("note.txt"), "line1\nold\nline3\n").unwrap();

    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::ultra_saver())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    // 1. Uncaught STALE_REVISION edit -> structured JSON output has code, message, and detail.slice
    let res_stale = runner
        .execute(
            CallId::new("rc-stale"),
            "run_code".into(),
            json!({
                "code": "return await h.edit('note.txt', [{ start: 2, end: 2, old_anchor: 'old', new_text: 'new' }], { expected_rev: '00000000' });",
                "rationale": "Trigger uncaught STALE_REVISION and verify detail.slice reaches model"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_stale.is_error);
    let v_stale: Value = serde_json::from_str(&res_stale.output)
        .unwrap_or_else(|e| panic!("expected JSON output, got {}: {e}", res_stale.output));
    assert_eq!(v_stale["ok"], false);
    assert_eq!(v_stale["error"]["code"], "STALE_REVISION");
    assert!(
        v_stale["error"]["detail"]["slice"].is_string()
            || v_stale["error"]["detail"]["slice"].is_object()
            || !v_stale["error"]["detail"]["slice"].is_null(),
        "expected detail.slice in output, got: {v_stale}"
    );
    let stale_str = serde_json::to_string(&v_stale["error"]["detail"]).unwrap();
    assert!(stale_str.contains("line1") || stale_str.contains("old"), "detail={stale_str}");

    // 2. Script exception after writing broken.mjs -> preserves applied_file_changes, preflight Failed, and PREFLIGHT_FAILED_NO_SQUASH
    let res_broken = runner
        .execute(
            CallId::new("rc-broken-throw"),
            "run_code".into(),
            json!({
                "code": "await h.write('broken.mjs', 'const = ;'); throw new Error('after-write');",
                "rationale": "Verify failed script preserves batch report and PREFLIGHT_FAILED_NO_SQUASH"
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_broken.is_error);
    assert_eq!(res_broken.applied_file_changes, 1);
    assert_eq!(res_broken.preflight_status, Some(PreflightCompileStatus::Failed));
    assert!(root.join("broken.mjs").exists());
    let v_broken: Value = serde_json::from_str(&res_broken.output).unwrap();
    assert_eq!(v_broken["ok"], false);
    assert_eq!(v_broken["applied_writes_retained"], true);
    assert_eq!(v_broken["applied_changes"].as_array().unwrap().len(), 1);
    assert_eq!(v_broken["rejection_code"], "PREFLIGHT_FAILED_NO_SQUASH");
    assert_eq!(v_broken["preflight"]["status"], "failed");
    assert!(!v_broken["diagnostics"].as_array().unwrap().is_empty());

    // 3. Preserve the actual preflight verdict on an abnormal runner termination (timeout after
    // isolated microtask throw in the hardened worker-thread sandbox). JSON is checked in process,
    // while plain text has no checker. A valid .mjs file was a poor skipped-check fixture: node --check can pass it.
    for (path, expected, status) in [
        ("kept.json", PreflightCompileStatus::Passed, "passed"),
        ("kept.txt", PreflightCompileStatus::Skipped, "skipped"),
    ] {
        let res_crash = runner
            .execute(
                CallId::new(format!("rc-crash-after-write-{status}")),
                "run_code".into(),
                json!({
                    "code": format!("await h.write('{path}', '{{}}'); queueMicrotask(() => {{ throw new Error('crash'); }}); await new Promise(() => {{}});"),
                    "timeout_ms": 1000,
                    "rationale": "Verify abnormal run_code failure preserves BatchReport applied_file_changes and preflight"
                }),
                CancellationToken::new(),
            )
            .await;
        assert!(res_crash.is_error);
        assert_eq!(res_crash.applied_file_changes, 1);
        assert_eq!(res_crash.preflight_status, Some(expected));
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap().trim(), "{}");
        let v_crash: Value = serde_json::from_str(&res_crash.output).unwrap();
        assert_eq!(v_crash["ok"], false);
        assert!(
            matches!(v_crash["error"]["code"].as_str(), Some("TIMEOUT" | "RUNNER_CRASHED")),
            "unexpected error code: {v_crash}"
        );
        assert_eq!(v_crash["applied_writes_retained"], true);
        assert_eq!(v_crash["applied_changes"].as_array().unwrap().len(), 1);
        assert_eq!(v_crash["preflight"]["status"], status);
    }
}

// ── W14 r1 回归：重启续接 / 取消归档 / 旧 run 停止（P1/P2） ──

struct AgyScript {
    lines: Vec<String>,
    hold: Duration,
}

/// 可控的 AGY 进程替身：按脚本回放 stream-json，并支持长跑与强杀计数。
pub(super) struct AgyMock {
    scripts: Mutex<VecDeque<AgyScript>>,
    calls: Mutex<Vec<String>>,
    stdin: Mutex<Vec<String>>,
    killed: Arc<std::sync::atomic::AtomicUsize>,
}

impl AgyMock {
    pub(super) fn new() -> Self {
        Self {
            scripts: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            stdin: Mutex::new(Vec::new()),
            killed: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    pub(super) fn push(&self, lines: Vec<String>, hold: Duration) {
        self.scripts.lock().unwrap().push_back(AgyScript { lines, hold });
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn killed_count(&self) -> usize {
        self.killed.load(Ordering::SeqCst)
    }

    fn last_argv(&self) -> String {
        self.calls.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

pub(super) fn agy_init_line(conv: &str) -> String {
    format!(r#"{{"event":"init","conversation_id":"{conv}"}}"#)
}

pub(super) fn agy_result_line(conv: &str, text: &str) -> String {
    format!(
        r#"{{"event":"result","result":{{"conversation_id":"{conv}","status":"SUCCESS","response":"{text}","usage":{{"input_tokens":11,"output_tokens":3,"thinking_tokens":1}}}}}}"#
    )
}

impl AgyCommandRunner for AgyMock {
    fn version(&self, _agy_bin: &Path) -> std::result::Result<String, ProviderError> {
        Ok("1.5.9-mock".to_owned())
    }

    fn usage(&self, _agy_bin: &Path) -> std::result::Result<String, ProviderError> {
        Ok(json!({
            "command": {
                "name": "usage",
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [{
                            "id": "gemini-5h",
                            "name": "Five Hour Limit Remaining",
                            "window": "5h",
                            "remaining_fraction": 0.9,
                            "reset_time": "2099-01-01T00:00:00Z"
                        }]
                    }]
                }
            }
        })
        .to_string())
    }

    fn mcp_add(&self, _agy_bin: &Path, _script_path: &str) -> std::result::Result<(), ProviderError> {
        Ok(())
    }

    fn spawn_turn(
        &self,
        _agy_bin: &Path,
        args: &[String],
        _cwd: &Path,
        stdin_payload: &str,
        _env_vars: &[(String, String)],
    ) -> std::result::Result<SpawnedAgyTurn, ProviderError> {
        self.calls.lock().unwrap().push(args.join(" "));
        self.stdin.lock().unwrap().push(stdin_payload.to_owned());
        let script =
            self.scripts.lock().unwrap().pop_front().unwrap_or(AgyScript { lines: Vec::new(), hold: Duration::ZERO });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let killed = Arc::new(AtomicBool::new(false));
        let killed_script = Arc::clone(&killed);
        let killed_wait = Arc::clone(&killed);
        let killed_hook = Arc::clone(&killed);
        let kill_counter = Arc::clone(&self.killed);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in script.lines {
                if killed_script.load(Ordering::Acquire) {
                    break;
                }
                let _ = tx.send(line);
            }
            let start = std::time::Instant::now();
            while start.elapsed() < script.hold && !killed_script.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = done_tx.send(());
        });
        let wait_handle = std::thread::spawn(move || {
            let _ = done_rx.recv();
            Some(if killed_wait.load(Ordering::Acquire) { 1 } else { 0 })
        });
        let stderr_handle = std::thread::spawn(String::new);
        Ok(SpawnedAgyTurn {
            pid: 4242,
            stdout_lines: rx,
            stderr_handle,
            wait_handle,
            kill_fn: Box::new(move |_pid| {
                kill_counter.fetch_add(1, Ordering::SeqCst);
                killed_hook.store(true, Ordering::Release);
            }),
        })
    }
}

struct NoopTools;

impl ToolRunner for NoopTools {
    fn execute(
        &self,
        _call_id: CallId,
        _name: String,
        _input: Value,
        _cancel: CancellationToken,
    ) -> BoxFuture<ToolExecResult> {
        Box::pin(async { ToolExecResult::ok_readonly("ok") })
    }
}

pub(super) fn install_agy(registry: &ProviderRegistry, mock: Arc<AgyMock>) -> Arc<AgyBridge> {
    let cfg = AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, ..AgyBridgeConfig::default() };
    let bridge = Arc::new(AgyBridge::with_runner(cfg, mock));
    registry.set_agy_bridge(Arc::clone(&bridge));
    registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: String::new(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    bridge
}

async fn assert_direct_agy_subagent_usage(
    lines: Vec<String>,
    succeeds: bool,
    expected: (u64, u64, u64, u64),
    partial: bool,
    prefetch: bool,
) -> String {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    f.service.registry.set_agy_bridge(Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig {
            agy_bin: Some(f._dir.path().join("fake-agy")),
            agents_dir: None,
            brain_dir: None,
            settings_path: None,
            auto_register_mcp: false,
            rate_limit_max_retries: 0,
            ..Default::default()
        },
        mock.clone(),
    )));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    f.service.registry.set_test_availability("agy", true);
    mock.push(lines, Duration::ZERO);
    let sid = f.create();
    let mut runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::default())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    let (result, meta) = runner
        .execute_subagent_detailed(
            CallId::new("agy-metering"),
            json!({"model":"agy/gemini-4-hydrogen-low", "context":"fresh", "allow_write":false,
               "brief":"Inspect fixture", "automatic":prefetch,
               "trigger":if prefetch { "prefetch" } else { "manual" }}),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(mock.call_count(), 1, "{}", result.output);
    assert_eq!(!result.is_error, succeeds, "{}", result.output);
    let events = f.events(&sid, if succeeds { "subagent.completed" } else { "subagent.failed" });
    assert_eq!(events.len(), 1);
    let usage = meta.usage.expect("AGY subagent usage");
    assert_eq!(events[0]["usage"], json!(usage));
    assert_eq!(events[0]["usage_request_key"], meta.request_key);
    let (row, row_partial, purpose, cache_write) = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT input_uncached, output_total, cache_read, reasoning_output_subset,
                    coalesce(json_extract(native_json, '$.partial'), 0), purpose, cache_write_total
               FROM usage WHERE request_key=?1",
                [&meta.request_key],
                |r| {
                    Ok((
                        (r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?, r.get::<_, u64>(3)?),
                        r.get::<_, bool>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<u64>>(6)?,
                    ))
                },
            )?)
        })
        .unwrap();
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.cache_read_tokens, usage.reasoning_tokens.unwrap()),
        row
    );
    assert_eq!(row, expected);
    assert_eq!(events[0]["usage_partial"], partial);
    assert_eq!(row_partial, partial);
    assert_eq!(purpose, if prefetch { "prefetch" } else { "subagent" });
    assert!(!usage.cache_write_known);
    assert_eq!(usage.cache_write_tokens, 0);
    assert_eq!(cache_write, None);
    result.output
}

/// The tool runner of a parent session that approves everything and may dispatch children.
fn parent_runner(f: &Fixture, sid: &str) -> SessionToolRunner {
    let mut runner = SessionToolRunner::new(
        sid.to_owned(),
        "isolated".into(),
        f.service.resolve_workspace_path("isolated").unwrap(),
        f.service.store.clone(),
        Arc::new(Mutex::new(HarnessFeatures::default())),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    runner.subagent_registry = Some(Arc::downgrade(&f.service.registry));
    runner
}

/// Starts an AGY child that never answers, stops it while one of its tools is still writing, and returns the parent's result.
///
/// An automatic child has a fixed deadline; any other child is cancelled here, because its deadline does not run while a tool does.
async fn interrupted_agy_child(automatic: bool) -> ToolExecResult {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    mock.push(vec![agy_init_line("interrupted-child")], Duration::from_secs(60));
    let sid = f.create();
    let runner = parent_runner(&f, &sid);
    let input = json!({
        "model": "agy/gemini-4-hydrogen-low", "context": "fresh", "allow_write": !automatic, "brief": "Change the fixture",
        "automatic": automatic, "trigger": if automatic { "prefetch" } else { "manual" }, "timeout_ms": 1_000,
    });
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let child =
        tokio::spawn(
            async move { runner.execute_subagent_detailed(CallId::new("agy-interrupted"), input, cancel).await.0 },
        );
    let child_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let started = f.events(&sid, "subagent.started");
            if let Some(id) = started.first().and_then(|event| event["child_id"].as_str()) {
                if mock.call_count() == 1 {
                    break id.to_owned();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the child starts");
    let mcp = f.service.registry.agy_mcp();
    let writing = mcp.tool_activity(&child_id).start();
    if !automatic {
        stop.cancel();
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        while mock.killed_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the child process is stopped");
    let mut written = ToolExecResult::ok_readonly("wrote fixture.txt");
    written.applied_file_changes = 1;
    mcp.record_completed_for_test(&child_id, CallId::new("late-write"), "write".into(), written);
    drop(writing);
    tokio::time::timeout(Duration::from_secs(30), child).await.expect("the parent gets a result").unwrap()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_agy_child_reports_the_files_it_changed() {
    let result = interrupted_agy_child(false).await;
    assert!(result.is_error, "{}", result.output);
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_timed_out_agy_child_reports_a_write_that_ended_after_the_deadline() {
    let result = interrupted_agy_child(true).await;
    assert_eq!(result.applied_file_changes, 1, "{}", result.output);
    assert!(result.output.contains("wrote fixture.txt"), "{}", result.output);
}

/// The CLI reads input only when a turn starts: the notice ends the turn between two tool calls and opens the next one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_agy_child_reads_the_quota_notice_as_the_input_of_its_next_turn() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    // The account of the mock has used 10 %.
    f.service
        .store
        .write_with(|tx, _| {
            tx.execute(
                "INSERT INTO meta(key,value_json) VALUES ('quota_automation_settings','{\"threshold_percent\":5}')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    bridge.query_usage().await.unwrap();
    let step = json!({"event":"step_update", "step_update":{
        "step_type":"agent_response", "state":"DONE", "step_index":0, "text_delta":"half done",
        "usage":{"input_tokens":7, "output_tokens":3, "cache_read_tokens":2, "thinking_tokens":1}
    }});
    mock.push(vec![agy_init_line("noticed"), step.to_string()], Duration::from_secs(60));
    mock.push(vec![agy_init_line("noticed"), agy_result_line("noticed", "wrapped up")], Duration::ZERO);
    let sid = f.create();
    let runner = parent_runner(&f, &sid);
    let input = json!({"name": "scan", "model": "agy/gemini-4-hydrogen-low", "context": "fresh", "task": "Check it"});
    let child = tokio::spawn(async move {
        runner.execute_subagent_detailed(CallId::new("agy-noticed"), input, CancellationToken::new()).await
    });
    let child_id = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let started = f.events(&sid, "subagent.started");
            if let Some(id) = started.first().and_then(|event| event["child_id"].as_str()) {
                if !f.events(id, "message.part").is_empty() {
                    break id.to_owned();
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the child answers");
    let tool = f.service.registry.agy_mcp().tool_activity(&child_id).start();
    f.service.quota_tick(auth::now_ms()).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((mock.call_count(), mock.killed_count()), (1, 0), "a running tool is not cut off");
    drop(tool);
    let (result, meta) = tokio::time::timeout(Duration::from_secs(30), child).await.expect("the child ends").unwrap();
    assert!(!result.is_error && result.output.contains("wrapped up"), "{}", result.output);
    assert_eq!(mock.call_count(), 2);
    assert!(mock.last_argv().contains("--conversation noticed"), "{}", mock.last_argv());
    let prompt = mock.stdin.lock().unwrap()[1].clone();
    assert!(prompt.contains("【Harness 额度自动通知】5 小时额度已用 10.0%"), "{prompt}");
    let usage = meta.usage.expect("usage of both turns");
    assert_eq!((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens), (18, 6, 2));
    for stream in [&sid, &child_id] {
        let warnings = f.events(stream, "provider.warning");
        let states: Vec<_> =
            warnings.iter().filter(|e| e["code"] == "QUOTA_CHILD_NOTICE").map(|e| e["state"].clone()).collect();
        assert_eq!(states, ["told"], "{warnings:?}");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_agy_child_answer_is_stored_in_order_with_few_commits() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_test_availability("agy", true);
    let words: Vec<String> = (0..400).map(|n| format!("w{n} ")).collect();
    let mut lines = vec![agy_init_line("long-answer")];
    lines.extend(words.iter().map(|word| {
        json!({"event":"step_update", "step_update":{
            "step_type":"agent_response", "state":"DONE", "step_index":0, "text_delta":word
        }})
        .to_string()
    }));
    lines.push(json!({"event":"result", "result":{"status":"SUCCESS"}}).to_string());
    mock.push(lines, Duration::ZERO);
    let sid = f.create();
    let runner = parent_runner(&f, &sid);
    let before = f.service.store.write_generation();
    let input = json!({"model": "agy/gemini-4-hydrogen-low", "context": "fresh", "brief": "Write a long answer"});
    let (result, _) = runner.execute_subagent_detailed(CallId::new("agy-long"), input, CancellationToken::new()).await;
    let commits = f.service.store.write_generation() - before;
    assert!(!result.is_error, "{}", result.output);
    assert!(result.output.contains(words.concat().trim()), "{}", result.output);
    let child = f.events(&sid, "subagent.started")[0]["child_id"].as_str().unwrap().to_owned();
    let stored: String =
        f.events(&child, "message.part").iter().map(|part| part["text"].as_str().unwrap().to_owned()).collect();
    assert_eq!(stored, words.concat());
    assert!(commits < 100, "{commits} commits for 400 fragments");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_long_answer_keeps_both_ends_and_an_archive_handle() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"step_update", "step_update":{
            "step_type":"agent_response", "state":"DONE", "step_index":2,
            "text_delta":format!("HEAD{}TAIL", "验".repeat(9_000))
        }})
        .to_string(),
    );
    lines.push(
        json!({"event":"result", "result":{"status":"SUCCESS", "usage":{
            "input_tokens":16, "output_tokens":10, "cache_read_tokens":8, "thinking_tokens":3
        }}})
        .to_string(),
    );
    let output = assert_direct_agy_subagent_usage(lines, true, (16, 10, 8, 3), false, false).await;
    assert!(output.contains("HEAD") && output.contains("TAIL"));
    assert!(output.contains("output_truncated: true") && output.contains("h.evidence_slice"));
    assert!(output.len() < 24_000);
}

fn agy_metering_steps() -> Vec<String> {
    let mut lines = vec![agy_init_line("conv-metering")];
    for (idx, (input, output, cache_read, thinking)) in [(7, 3, 2, 1), (11, 5, 9, 4)].into_iter().enumerate() {
        lines.push(
            json!({"event":"step_update", "step_update":{
                "step_type":"agent_response", "state":"DONE", "step_index":idx, "text_delta":"finding ",
                "usage":{"input_tokens":input, "output_tokens":output,
                         "cache_read_tokens":cache_read, "thinking_tokens":thinking}
            }})
            .to_string(),
        );
    }
    lines
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_prefers_whole_terminal_summary() {
    let mut lines = agy_metering_steps();
    // Deliberately smaller in some fields: the summary must replace, not merge or take maxima.
    lines.push(
        json!({"event":"result", "result":{"status":"SUCCESS", "usage":{
            "input_tokens":16, "output_tokens":10, "cache_read_tokens":8, "thinking_tokens":3
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, true, (16, 10, 8, 3), false, true).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_keeps_step_subtotal_without_result() {
    assert_direct_agy_subagent_usage(agy_metering_steps(), false, (18, 8, 11, 5), true, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_keeps_step_subtotal_on_zero_error_summary() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"result", "result":{"status":"ERROR", "error":"fixture error", "usage":{
            "input_tokens":0, "output_tokens":0, "cache_read_tokens":0, "thinking_tokens":0
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, false, (18, 8, 11, 5), true, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_uses_nonzero_error_summary() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"result", "result":{"status":"ERROR", "error":"fixture error", "usage":{
            "input_tokens":0, "output_tokens":0, "cache_read_tokens":17, "thinking_tokens":0
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, false, (0, 0, 17, 0), false, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_uses_rate_limit_summary_without_retry() {
    let mut lines = agy_metering_steps();
    lines.push(
        json!({"event":"result", "result":{"status":"ERROR", "error":"RESOURCE_EXHAUSTED", "usage":{
            "input_tokens":1, "output_tokens":2, "cache_read_tokens":3, "thinking_tokens":4
        }}})
        .to_string(),
    );
    assert_direct_agy_subagent_usage(lines, false, (1, 2, 3, 4), false, false).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_replays_lean_fixture() {
    let fixture = include_str!("../../../../bridge/agy/fixtures/sanitized/01-lean.jsonl");
    assert_direct_agy_subagent_usage(
        fixture.lines().map(str::to_owned).collect(),
        true,
        (415, 43, 0, 37),
        false,
        false,
    )
    .await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_agy_subagent_usage_replays_write_fixture() {
    let fixture = include_str!("../../../../bridge/agy/fixtures/w14c/p2-write-default.jsonl");
    assert_direct_agy_subagent_usage(
        fixture.lines().map(str::to_owned).collect(),
        true,
        (12244, 264, 7805, 135),
        false,
        false,
    )
    .await;
}

pub(super) fn register_mcp(registry: &ProviderRegistry, sid: &str) {
    registry.agy_mcp().register_session(sid, PathBuf::from("."), Arc::new(NoopTools));
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_images_are_skipped_with_replayable_warning() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    mock.push(vec![agy_init_line("image-conv"), agy_result_line("image-conv", "ok")], Duration::ZERO);
    install_agy(&f.service.registry, Arc::clone(&mock));
    let sid = create_agy_session(&f).await;
    register_mcp(&f.service.registry, &sid);
    let mut message = user_message("describe");
    message
        .blocks
        .push(Block::Image { blob: harness_types::BlobRef::from_bytes(b"secret-image", "image/png"), alt_text: None });
    let request = PreparedRequest {
        session_id: SessionId::new(&sid),
        run_id: RunId::new("image-run"),
        step_id: StepId::new("image-step"),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen-low".into(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: vec![],
        messages: vec![message],
        tools_schema: json!([]),
        max_output_tokens: 256,
    };
    let mut stream = f.service.registry.run_step(request, CancellationToken::new()).await.unwrap();
    while let Some(event) = stream.next().await {
        event.unwrap();
    }
    assert!(f.events(&sid, "provider.warning").iter().any(|e| e["code"] == "AGY_IMAGES_SKIPPED"));
    let stdin = mock.stdin.lock().unwrap().join("\n");
    assert!(stdin.contains("describe"));
    assert!(!stdin.contains("image/png"));
    assert!(!stdin.contains("secret-image"));
}

pub(super) fn user_message(text: &str) -> Message {
    Message {
        id: harness_types::ids::MessageId::new("m-user"),
        seq: 1,
        role: Role::User,
        blocks: vec![Block::Text { text: text.to_owned() }],
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::User { device_id: DeviceId::new("dev") },
        is_pinned: false,
        complete: true,
        native_items: Vec::new(),
    }
}

/// Raw run_step bypasses the actor, which would otherwise close each run.
fn finish_raw_run(f: &Fixture, sid: &str, run: &str) {
    append_internal_event(
        &f.service.dispatcher,
        sid,
        "run.finished",
        Some(run),
        json!({"run_id":run,"status":"succeeded","reason":"succeeded"}),
        None,
        auth::now_ms(),
    )
    .unwrap();
}

async fn run_agy_step(registry: &ProviderRegistry, sid: &str, run_id: &str) -> Vec<ModelEvent> {
    let request = PreparedRequest {
        session_id: SessionId::new(sid),
        run_id: RunId::new(run_id),
        step_id: StepId::new(format!("{run_id}-step")),
        provider_id: ProviderId::new("agy"),
        model_id: "gemini-4-hydrogen-low".to_owned(),
        tier: Tier::Med,
        thinking: ThinkingLevel::Medium,
        quota_bucket_id: QuotaBucketId::new("agy:gemini"),
        system_layers: Vec::new(),
        messages: vec![user_message("hello")],
        tools_schema: json!([]),
        max_output_tokens: 256,
    };
    let mut stream = registry.run_step(request, CancellationToken::new()).await.expect("run_step");
    let mut events = Vec::new();
    while let Some(ev) = stream.next().await {
        events.push(ev.expect("stream event"));
    }
    events
}

pub(super) async fn create_agy_session(f: &Fixture) -> String {
    f.service
        .session_create(
            &f.admin,
            command("agy-session", json!({"workspace_id": "isolated", "explicit_model": "agy/gemini-4-hydrogen-low"})),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_constraint_is_not_sent_to_the_agy_bridge() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = create_agy_session(&f).await;
    let text = "user-confirmed-only-for-native-http";
    f.service
        .session_update(
            &f.admin,
            command(
                "agy-rule",
                json!({
                    "session_id": sid, "expected_seq": f.seq(&sid),
                    "patch": {"session_constraint": {"text": text, "confirmed": true}}
                }),
            ),
        )
        .await
        .unwrap();

    mock.push(vec![agy_init_line("card-agy"), agy_result_line("card-agy", "fixture response")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-rule-turn",
                json!({
                    "session_id": sid, "skip_prefetch": true,
                    "content":[{"type":"text","text":"bridge fixture request"}]
                }),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    assert_eq!(mock.call_count(), 1);
    assert!(!mock.last_argv().contains(text));
    let stdin = mock.stdin.lock().unwrap();
    assert!(stdin[0].contains("bridge fixture request"));
    assert!(!stdin[0].contains(text));
    assert_eq!(
        f.service.session_get(json!({"session_id": sid})).unwrap()["summary"]["session_constraint"]["text"],
        text
    );
}

// 取消后立即回退：终态前正文和笔记已完成 / Finalize partial text and notes before an immediate post-cancel revert.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_r1_cancel_then_immediate_revert_waits_for_partial_finalization() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "seed".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cancel-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    let partial = r#"discard partial <note kind="progress" status="active">discard note</note>"#;
    *f.model.pause_after_first.lock().unwrap() = Some(Arc::new(tokio::sync::Notify::new()));
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: partial.into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cancel-partial",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"discard branch"}]}),
            ),
        )
        .await
        .unwrap();
    let run = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let live = f.service.registry.run_live_states.lock().unwrap().iter().find_map(|(run, st)| {
                if st.lock().unwrap().text.contains("discard partial") {
                    Some(run.clone())
                } else {
                    None
                }
            });
            if let Some(run) = live {
                break run;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.service.turn_interrupt(&f.admin, command("cancel-now", json!({"session_id":sid,"run_id":run}))).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.revert",
            command(
                "cancel-revert",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":cp,"mode":"context_only"}),
            ),
        )
        .await
        .unwrap();
    let before = f.service.session_get(json!({"session_id":sid,"include":"timeline"})).unwrap();
    assert!(!before["messages"].to_string().contains("discard"));
    let ordering: Vec<String> = f
        .service
        .store
        .read_with(|c| {
            let mut q = c.prepare("SELECT type FROM event WHERE stream_id=?1 AND run_id=?2 ORDER BY seq")?;
            let rows = q.query_map((&sid, &run), |r| r.get(0))?;
            Ok(rows.collect::<std::result::Result<_, _>>()?)
        })
        .unwrap();
    assert!(ordering.contains(&"message.finalized".to_owned()));
    assert!(ordering.contains(&"note.recorded".to_owned()));
    assert_eq!(ordering.last().unwrap(), "run.finished");
    let actor = f.service.ensure_session(&sid).unwrap().context_snapshot().await.unwrap();
    let replay = reconstruct_session_context_from_events(&f.service.store, &SessionId::new(&sid)).unwrap();
    assert_eq!(
        serde_json::to_value(actor.window_messages).unwrap(),
        serde_json::to_value(replay.window_messages).unwrap()
    );
    assert_eq!(f.restart().session_get(json!({"session_id":sid,"include":"timeline"})).unwrap(), before);
}

// W17: 后端发件箱失败不确认；重启仍可重试 / Failed backend streams never acknowledge the durable outbox.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_backend_context_outbox_ack_only_after_finished_and_survives_restart() {
    let f = Fixture::new();
    let sid = f.create();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("handoff", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"skeletal_handoff"})),
        )
        .await
        .unwrap();
    let (seq, spec) = pending_backend_context(&f.service.store, &sid, "claude").unwrap().unwrap();
    assert_eq!(spec.reason, harness_types::events::ContextActivationReason::SkeletalHandoff);
    let failed = BackendStreamAdapter {
        inner: Box::pin(futures_util::stream::iter(vec![Err(ProviderError::Protocol {
            message: "injected failure".into(),
        })])),
        dispatcher: f.service.dispatcher.clone(),
        session_id: sid.clone(),
        run_id: "failed".into(),
        expected_resume_ref: None,
        resume_ref_of: Arc::new(|_| None),
        checkpoint_sink: Some(BackendCheckpointSink {
            store: f.service.store.clone(),
            session_id: sid.clone(),
            backend_kind: "claude".into(),
        }),
        persisted_ref: None,
        warned_divergence: false,
        checkpoints_committed: true,
        pending_context_ack: Some(seq),
    };
    assert!(failed.into_stream().next().await.unwrap().is_err());
    let restarted = f.restart();
    assert_eq!(pending_backend_context(&restarted.store, &sid, "claude").unwrap().unwrap().0, seq);
    let succeeded = BackendStreamAdapter {
        inner: Box::pin(futures_util::stream::iter(vec![Ok(BackendEvent::Model(ModelEvent::Finished {
            finish_reason: "stop".into(),
            native_finish_reason: None,
        }))])),
        dispatcher: f.service.dispatcher.clone(),
        session_id: sid.clone(),
        run_id: "success".into(),
        expected_resume_ref: None,
        resume_ref_of: Arc::new(|_| None),
        checkpoint_sink: Some(BackendCheckpointSink {
            store: f.service.store.clone(),
            session_id: sid.clone(),
            backend_kind: "claude".into(),
        }),
        persisted_ref: None,
        warned_divergence: false,
        checkpoints_committed: true,
        pending_context_ack: Some(seq),
    };
    assert!(succeeded.into_stream().next().await.unwrap().is_ok());
    assert!(pending_backend_context(&restarted.store, &sid, "claude").unwrap().is_none());
    assert!(pending_backend_context(&restarted.store, &sid, "agy").unwrap().is_some());
}

// RPC 省略目标时也必须解析最近 squash，并在提交前拒绝不可交付锚点 / Validate the fallback squash boundary before an implicit RPC commit.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_r1_rpc_implicit_squash_checks_fallback_native_deliverability() {
    let f = Fixture::new();
    let sid = f.create();
    *f.model.caps.lock().unwrap() = Some(RequestCapabilities::native_api(200_000));
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "seed".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "implicit-seed",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let cp =
        f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap()["active_checkpoint_id"].clone();
    f.service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command(
                "first-squash",
                json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"rewind_squash","target_checkpoint_id":cp}),
            ),
        )
        .await
        .unwrap();
    // 以无活进程白名单的 Claude 供应商复现不可交付状态 / Install a Claude provider with no live whitelist to reproduce undeliverability.
    let bridge = Arc::new(ClaudeBridge::new(Default::default()));
    let mut report = harness_providers::claude_bridge::ClaudeSelfCheckReport::degraded("fixture");
    report.capabilities.rewind_available = true;
    bridge.apply_self_check_report(report);
    f.service.registry.set_claude_bridge(bridge);
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://claude".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    let before = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    assert!(before["active_checkpoint_id"].as_str().unwrap().starts_with("ckpt-squash"));
    let error = f
        .service
        .session_context_mutate(
            &f.admin,
            "session.compact",
            command("implicit-second", json!({"session_id":sid,"expected_seq":f.seq(&sid),"mode":"rewind_squash"})),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, -32019);
    assert_eq!(error.message, "UNSAFE_REWIND_ANCHOR");
    assert_eq!(f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap(), before);
}

// 不安全的订阅检查点必须在 RPC 变更之前拒绝 / Reject unsafe subscription checkpoints before RPC mutation.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_unsafe_native_checkpoint_rpc_has_no_side_effects() {
    let f = Fixture::new();
    let sid = f.create();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "checkpoint seed".into() }]);
    f.service
        .turn_send(
            &f.admin,
            command(
                "unsafe-seed",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"seed"}]
                }),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let before = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    let bridge = Arc::new(ClaudeBridge::new(Default::default()));
    let mut report = harness_providers::claude_bridge::ClaudeSelfCheckReport::degraded("fixture");
    report.capabilities.rewind_available = true;
    bridge.apply_self_check_report(report);
    f.service.registry.set_claude_bridge(bridge);
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://claude".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    for (method, mode) in [("session.revert", "both"), ("session.compact", "rewind_squash")] {
        let error = f
            .service
            .session_context_mutate(
                &f.admin,
                method,
                command(
                    method,
                    json!({
                        "session_id":sid,"expected_seq":before["view_revision"],
                        "target_checkpoint_id":before["active_checkpoint_id"],"mode":mode
                    }),
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, -32019);
        assert_eq!(error.message, "UNSAFE_REWIND_ANCHOR");
        assert_eq!(f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap(), before);
    }
    assert!(f.service.validate_native_target(&sid, &ProviderId::new("test"), Some("unobserved-uuid")).is_err());
}

// 白名单丢失必须作为持久失败暴露，不能悄悄继续 / Whitelist loss must be a durable failure, never silent continuation.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_rewind_whitelist_loss_is_a_durable_user_visible_failure() {
    let f = Fixture::new();
    let sid = f.create();
    *f.model.failure.lock().unwrap() = Some(ProviderError::Protocol {
        message: "[REWIND_WHITELIST_LOST] scheduled rewind lost its live whitelist".into(),
    });
    f.service
        .turn_send(
            &f.admin,
            command(
                "lost-whitelist",
                json!({
                    "session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue after rewind"}]
                }),
            ),
        )
        .await
        .unwrap();
    let terminal = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(event) = f.events(&sid, "run.finished").first() {
                break event.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(terminal["status"], "failed");
    assert!(terminal["reason"].as_str().unwrap().contains("REWIND_WHITELIST_LOST"));
    let restarted = f.restart();
    let reason: String = restarted
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT json_extract(payload_json,'$.reason') FROM event WHERE stream_id=?1 AND type='run.finished'",
                [&sid],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert!(reason.contains("REWIND_WHITELIST_LOST"));
}

// AGY 明确退化为抽骨换窗，新 conversation 必须携带前缀并告警。
// AGY explicitly degrades to skeletal handoff, with a prefixed new conversation and warnings.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn w17_agy_squash_degrades_to_warned_handoff_and_new_conversation() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let initial = install_agy(&f.service.registry, mock.clone());
    let agents = f._dir.path().join("agents-w17");
    let mut config = initial.config().clone();
    config.agents_dir = Some(agents.clone());
    let bridge = Arc::new(AgyBridge::with_runner(config, mock.clone()));
    f.service.registry.set_agy_bridge(bridge.clone());
    let sid = create_agy_session(&f).await;
    mock.push(vec![agy_init_line("conv-old"), agy_result_line("conv-old", "W17_AGY_T1")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-first",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"remember W17_AGY_T1"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;
    let tower = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    let child_cancel = CancellationToken::new();
    let child_done = CancellationToken::new();
    // A live registry entry after the squash cutoff. Mark its wait handle ready so a
    // regression is reported by the cancellation assertion rather than a hanging test.
    child_done.cancel();
    f.service.registry.subagent_runs.lock().unwrap().insert(
        "w17-live-child".into(),
        subagent_background::LiveRun {
            hot: None,
            parent: sid.clone(),
            cancel: child_cancel.clone(),
            done: child_done,
            dispatch_seq: Some(f.seq(&sid).parse::<u64>().unwrap() + 1),
            readonly: false,
            started_ms: 0,
            next_turn: None,
        },
    );
    let result=f.service.session_context_mutate(&f.admin,"session.compact",command("agy-squash",json!({"session_id":sid,"expected_seq":f.seq(&sid),"target_checkpoint_id":tower["active_checkpoint_id"],"mode":"rewind_squash"}))).await.unwrap();
    assert_eq!(result["squash_outcome"]["outcome"], "degrade_to_handoff_only");
    f.service.registry.subagent_runs.lock().unwrap().remove("w17-live-child");
    assert!(!child_cancel.is_cancelled(), "rotate-only compact must not cancel a live child");
    let after = f.service.session_get(json!({"session_id":sid,"include":"tower"})).unwrap();
    assert_eq!(result["epoch_id"], after["tower_summary"]["epoch_id"]);
    assert_ne!(result["epoch_id"], tower["tower_summary"]["epoch_id"]);
    mock.push(vec![agy_init_line("conv-new"), agy_result_line("conv-new", "remembered")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-next",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"continue"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(!mock.last_argv().contains("--conversation conv-old"));
    let agent = std::fs::read_to_string(agents.join(format!("harness-{sid}")).join("agent.md")).unwrap();
    assert!(agent.contains("W17_AGY_T1"), "{agent}");
    let warnings = f.events(&sid, "provider.warning");
    assert!(warnings.iter().any(|w| w["code"] == "SQUASH_HANDOFF_ONLY"));
    assert!(warnings.iter().any(|w| w["code"] == "AGY_HANDOFF_REBUILD"));
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-new"));
    bridge.close_session(&sid);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_resumes_persisted_agy_conversation() {
    let f = Fixture::new();
    let sid = f.create();
    let mock1 = Arc::new(AgyMock::new());
    mock1.push(vec![agy_init_line("conv-serving-1"), agy_result_line("conv-serving-1", "hi")], Duration::ZERO);
    install_agy(&f.service.registry, mock1.clone());
    register_mcp(&f.service.registry, &sid);

    let events = run_agy_step(&f.service.registry, &sid, "run-1").await;
    finish_raw_run(&f, &sid, "run-1");
    assert!(events.iter().any(|e| matches!(e, ModelEvent::TextDelta { text } if text == "hi")));
    assert_eq!(
        load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(),
        Some("conv-serving-1"),
        "CheckpointCaptured must be persisted"
    );

    // 模拟进程重启：全新 registry + 全新 AgyBridge（内存为空），同一个 store。
    let registry2 = Arc::new(ProviderRegistry::new(f.service.dispatcher.clone()));
    let service2 = RuntimeService::new(
        f.service.store.clone(),
        f.service.dispatcher.clone(),
        Arc::clone(&registry2),
        f.service.default_bindings.lock().unwrap().clone(),
    )
    .unwrap();
    let mock2 = Arc::new(AgyMock::new());
    mock2.push(vec![agy_init_line("conv-serving-1"), agy_result_line("conv-serving-1", "again")], Duration::ZERO);
    install_agy(&registry2, mock2.clone());
    register_mcp(&registry2, &sid);
    let events2 = run_agy_step(&registry2, &sid, "run-2").await;
    finish_raw_run(&f, &sid, "run-2");
    assert!(events2.iter().any(|e| matches!(e, ModelEvent::TextDelta { text } if text == "again")));
    assert!(
        mock2.last_argv().contains("--conversation conv-serving-1"),
        "restarted bridge must resume the persisted conversation: {}",
        mock2.last_argv()
    );
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-serving-1"));

    // 后端静默另起新会话时，必须显式发出 provider.warning，而不是当作新会话。
    mock2.push(vec![agy_init_line("conv-unexpected"), agy_result_line("conv-unexpected", "reset")], Duration::ZERO);
    let _ = run_agy_step(&registry2, &sid, "run-3").await;
    let warnings = f.events(&sid, "provider.warning");
    assert!(
        warnings.iter().any(|w| w["message"].as_str().unwrap_or_default().contains("BACKEND_CONTEXT_RESET")),
        "expected BACKEND_CONTEXT_RESET warning, got {warnings:?}"
    );
    service2.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn unarchive_re_registers_mcp_and_turn_succeeds() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = create_agy_session(&f).await;
    let _ = f.service.ensure_session(&sid).unwrap();
    assert!(f.service.registry.agy_mcp().session_env(&sid).is_ok());

    f.service
        .session_update(
            &f.admin,
            command(
                "archive-session",
                json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"archived": true}}),
            ),
        )
        .await
        .unwrap();
    assert!(f.service.registry.agy_mcp().session_env(&sid).is_err(), "archiving deregisters MCP");

    f.service
        .session_update(
            &f.admin,
            command(
                "unarchive-session",
                json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"archived": false}}),
            ),
        )
        .await
        .unwrap();
    assert!(f.service.registry.agy_mcp().session_env(&sid).is_ok(), "un-archiving must re-register the MCP session");

    mock.push(vec![agy_init_line("conv-unarchive"), agy_result_line("conv-unarchive", "ok")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-after-unarchive",
                json!({"session_id": sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": "hi"}]}),
            ),
        )
        .await
        .unwrap();
    let finalized = f.finalized(&sid).await;
    assert_eq!(finalized["text"], "ok");
    assert_eq!(mock.call_count(), 1);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_interrupt_does_not_cancel_started_agy_turn() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = create_agy_session(&f).await;
    let _ = f.service.ensure_session(&sid).unwrap();

    // 长跑回合：只发 init，不产生 result，保持 5 秒（直到被取消）。
    mock.push(vec![agy_init_line("conv-stale")], Duration::from_secs(5));
    f.service
        .turn_send(
            &f.admin,
            command(
                "start-turn",
                json!({"session_id": sid, "skip_prefetch": true,
                    "content": [{"type": "text", "text": "long"}]}),
            ),
        )
        .await
        .unwrap();

    let start = std::time::Instant::now();
    let bridge = f.service.registry.agy_bridge().expect("agy bridge");
    while !bridge.has_active_turn(&sid) {
        assert!(start.elapsed() < Duration::from_secs(10), "agy turn never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let active_run = bridge.active_turn_run_id(&sid).expect("active run");

    // 针对旧 run 的延迟停止请求：不得取消刚开始的新回合。
    let stale_run = format!("{sid}-run-999");
    let stale = f
        .service
        .turn_interrupt(&f.admin, command("stale-stop", json!({"session_id": sid, "run_id": stale_run})))
        .await
        .unwrap();
    assert_eq!(stale["status"], "already_terminal");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(bridge.has_active_turn(&sid), "a stop request for an old run cancelled the newly started agy turn");
    assert_eq!(mock.killed_count(), 0);

    // 真正匹配 run_id 的停止请求才应生效。
    let real = f
        .service
        .turn_interrupt(&f.admin, command("real-stop", json!({"session_id": sid, "run_id": active_run})))
        .await
        .unwrap();
    assert_eq!(real["status"], "requested");
    let start = std::time::Instant::now();
    while bridge.has_active_turn(&sid) {
        assert!(start.elapsed() < Duration::from_secs(5), "turn did not stop");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The bridge exits before the server's detached turn task commits its result.
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("server did not finalize the interrupted turn");
}

// Both interrupt and steer use this exact await/fallback path. The controlled
// cancel stub cannot return until A has exited and B's receiver is installed.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_cancel_handoff_during_actor_await_does_not_cancel_replacement() {
    for (was_cancelling, actor_cancelled) in [(true, true), (true, false), (false, false)] {
        let f = Fixture::new();
        let mock = Arc::new(AgyMock::new());
        let bridge = install_agy(&f.service.registry, mock.clone());
        let sid = "handoff";
        mock.push(vec![agy_init_line("conv-handoff")], Duration::from_secs(30));
        mock.push(vec![agy_init_line("conv-handoff")], Duration::from_secs(30));
        let mut a = bridge
            .run_turn(sid, "A", "gemini-4-hydrogen-low", ".", vec![], "A", None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(bridge.active_turn_run_id(sid).as_deref(), Some("A"));
        let (entered_tx, entered_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let cancel_stub = async {
            entered_tx.send(()).unwrap();
            resume_rx.await.unwrap();
            Ok::<_, Error>(actor_cancelled)
        };
        let request = cancel_with_agy_fallback(Some(&bridge), sid, Some("A"), was_cancelling, cancel_stub);
        let handoff = async {
            entered_rx.await.unwrap();
            assert!(bridge.signal_run_cancel(sid, "A"));
            while a.next().await.is_some() {}
            let b = bridge
                .run_turn(sid, "B", "gemini-4-hydrogen-low", ".", vec![], "B", None, CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(bridge.active_turn_run_id(sid).as_deref(), Some("B"));
            let kills = mock.killed_count();
            resume_tx.send(()).unwrap();
            (b, kills)
        };
        let (result, (mut b, kills)) =
            tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(request, handoff) }).await.unwrap();
        assert_eq!(result.unwrap(), (actor_cancelled, false), "stale request must enqueue no cancel to B");
        // The send result above proves no cancel was enqueued, independently of
        // when the consumer runs; also check its state and the process kill count.
        assert!(!bridge.is_turn_cancelling(sid));
        assert_eq!(mock.killed_count(), kills);
        assert_eq!(bridge.active_turn_run_id(sid).as_deref(), Some("B"));
        let current = cancel_with_agy_fallback(Some(&bridge), sid, Some("B"), false, async { Ok::<_, Error>(false) })
            .await
            .unwrap();
        assert_eq!(current, (false, true), "current run must receive a cancel");
        tokio::time::timeout(Duration::from_secs(30), async { while b.next().await.is_some() {} }).await.unwrap();
        assert!(mock.killed_count() > kills, "matching current run must still be killed");
    }
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_resident_stop_overtakes_blocked_rpc_on_same_websocket() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMessage};
    let f = Fixture::new();
    let sid = f.create();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, brain_dir: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    mock.push(vec![agy_init_line("stop-live")], Duration::from_secs(30));
    let mut stream = bridge
        .run_turn_with_options(
            &sid,
            "held-gate",
            "gemini-4-hydrogen-low",
            ".",
            vec![],
            "short",
            harness_providers::AgyTurnOptions { resident: true, ..Default::default() },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let allow = auth::Allowlist::new(vec![host.clone()], vec![format!("http://{host}")]).unwrap();
    let server = crate::Server::new(f.service.store.clone(), allow).unwrap().with_runtime(f.service.clone());
    let token = auth::load_or_create_key(&f._dir.path().join("auth")).unwrap();
    let serving = tokio::spawn(async move { axum::serve(listener, server.router()).await.unwrap() });
    let mut request = format!("ws://{host}/rpc").into_client_request().unwrap();
    request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
    request.headers_mut().insert("sec-websocket-protocol", "harness.rpc.v1".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    let frame = |id: &str, method: &str, params: Value| {
        WsMessage::Text(
            json!({
                "id":id,"jsonrpc":"2.0","method":method,"params":params,
            })
            .to_string()
            .into(),
        )
    };
    ws.send(frame(
        "init",
        "initialize",
        json!({
            "client":{"name":"test","version":"1"},"client_instance_id":"stop-test",
            "protocol":{"major":1,"min_minor":0,"max_minor":0}
        }),
    ))
    .await
    .unwrap();
    let reply = ws.next().await.unwrap().unwrap();
    assert!(serde_json::from_str::<Value>(reply.to_text().unwrap()).unwrap()["result"].is_object());

    let gate = f.service.update_gate.lock().await;
    ws.send(frame(
        "settings",
        "session.update",
        command(
            "settings-first",
            json!({
                "session_id":sid,"expected_seq":f.seq(&sid),"patch":{"thinking":"low"}
            }),
        ),
    ))
    .await
    .unwrap();
    ws.send(frame(
        "stop",
        "turn.interrupt",
        command(
            "early-stop",
            json!({
                "session_id":sid,"run_id":"held-gate"
            }),
        ),
    ))
    .await
    .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(30), ws.next())
        .await
        .expect("stop must get a reply while the ordinary RPC is blocked")
        .unwrap()
        .unwrap();
    let response: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(response["id"], "stop");
    assert_eq!(response["result"]["status"], "requested");
    let cancelled = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = stream.next().await {
            if matches!(ev, Err(ProviderError::Cancelled)) {
                return true;
            }
        }
        false
    })
    .await;
    drop(gate);
    assert_eq!(cancelled, Ok(true));
    let reply = tokio::time::timeout(Duration::from_secs(30), ws.next()).await.unwrap().unwrap().unwrap();
    let response: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(response["id"], "settings");
    assert!(response["result"].is_object(), "{response}");
    ws.close(None).await.unwrap();
    serving.abort();
    let _ = serving.await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_timeout_is_visible_terminal_idle_and_retryable_after_backend_switch() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig {
            agents_dir: None,
            auto_register_mcp: false,
            idle_timeout: Duration::from_millis(500),
            turn_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service.session_update(&f.admin,command("switch-agy-timeout",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"explicit_model":"agy/gemini-4-hydrogen-low","thinking":"low"}}))).await.unwrap();
    mock.push(vec![], Duration::from_secs(5));
    f.service
        .turn_send(
            &f.admin,
            command(
                "silent-agy",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hello"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let finished = f.events(&sid, "run.finished");
    assert_eq!(finished[0]["status"], "failed");
    assert!(finished[0]["reason"].as_str().unwrap().contains("AGY_TIMEOUT"));
    let state: String = f
        .service
        .store
        .read_with(|c| Ok(c.query_row("SELECT state FROM session WHERE id=?1", [&sid], |r| r.get(0))?))
        .unwrap();
    assert_eq!(state, "idle");
    assert!(f.events(&sid, "provider.warning").iter().any(|w| w["code"] == "AGY_STARTING"));
    assert!(mock.killed_count() > 0);
    mock.push(vec![agy_init_line("retry-ok"), agy_result_line("retry-ok", "retry succeeded")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "retry-agy",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"retry"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    let thinking: i64 = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row(
                "SELECT MAX(raw_thinking_tokens) FROM message WHERE session_id=?1 AND role='assistant'",
                [&sid],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(thinking, 1);
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_resident_feature_explicit_off_and_records_provider_warning_on_fallback() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service.session_update(&f.admin,command("switch-agy-res",json!({"session_id":sid,"expected_seq":f.seq(&sid),"patch":{"explicit_model":"agy/gemini-4-hydrogen-low","thinking":"low"}}))).await.unwrap();
    // Turn 1 with agy_resident explicitly off: goes straight to -p mode, no fallback warning.
    f.service
        .features_set(
            &f.admin,
            command("disable-res", json!({"scope":"session","id":sid,"patch":{"agy_resident":false}})),
        )
        .await
        .unwrap();
    mock.push(vec![agy_init_line("conv-r1"), agy_result_line("conv-r1", "print ok")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-default-off",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hi"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded");
    assert!(!f
        .events(&sid, "provider.warning")
        .iter()
        .any(|w| w["message"].as_str().is_some_and(|m| m.contains("AGY_RESIDENT_FALLBACK"))));
    // Enable agy_resident=true via features.set; AgyMock has no PTY runner so it must warn and fall back to -p cleanly.
    f.service
        .features_set(
            &f.admin,
            command("enable-res", json!({"scope":"session","id":sid,"patch":{"agy_resident":true}})),
        )
        .await
        .unwrap();
    mock.push(vec![agy_init_line("conv-r1"), agy_result_line("conv-r1", "fallback ok")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "turn-res-fb",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"hi2"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    assert!(f
        .events(&sid, "provider.warning")
        .iter()
        .any(|w| w["message"].as_str().is_some_and(|m| m.contains("AGY_RESIDENT_FALLBACK"))));
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_routes_to_sidecar_runs_tools_replays_signatures_and_errors_without_fallback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();
    let captured_reqs: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_reqs);

    let server_task = tokio::spawn(async move {
        // Turn 2 makes 2 requests (step 1 + step 2); Turn 3 gets 502 AGY_NO_REQUEST and retries max_retries=5 times (6 requests).
        for idx in 0..8usize {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0, "unexpected EOF reading request {idx}");
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let hdr_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let first_line = hdr_str.lines().next().unwrap_or("").to_owned();
            let content_len: usize = hdr_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            }
            let body_json: Value = serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
            captured_clone.lock().unwrap().push((first_line, body_json));

            match idx {
                0 => {
                    // Step 1 of Turn 2: return thought + signed functionCall for run_code
                    let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Need to compute 40+2\",\"thought\":true,\"thoughtSignature\":\"sig_t_1\"},{\"functionCall\":{\"id\":\"gw_call_1\",\"name\":\"run_code\",\"args\":{\"code\":\"return 40 + 2;\",\"rationale\":\"compute answer\"}},\"thoughtSignature\":\"sig_fc_1\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":500,\"cachedContentTokenCount\":0,\"candidatesTokenCount\":20,\"thoughtsTokenCount\":15}}\n\n";
                    let resp = format!(
      "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
      sse.len(),
      sse
     );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
                1 => {
                    // Step 2 of Turn 2: return final text + cached usage
                    let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"The result is 42.\",\"thoughtSignature\":\"sig_ans_2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":620,\"cachedContentTokenCount\":480,\"candidatesTokenCount\":12,\"thoughtsTokenCount\":8}}\n\n";
                    let resp = format!(
      "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
      sse.len(),
      sse
     );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
                _ => {
                    // Turn 3: gateway error before stream starts — must fail directly without falling back to AgyMock
                    let err_body = json!({
      "error": {
       "code": 502,
       "message": "agy exited before sending a generation request",
       "status": "UNAVAILABLE",
       "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "AGY_NO_REQUEST", "domain": "harness.agy-gateway"}]
      }
     }).to_string();
                    let resp = format!(
      "HTTP/1.1 502 Bad Gateway\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
      err_body.len(),
      err_body
     );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                }
            }
        }
    });

    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
  .session_update(
   &f.admin,
   command(
    "switch-agy-gw",
    json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"explicit_model": "agy/gemini-4-hydrogen-low", "thinking": "low"}}),
   ),
  )
  .await
  .unwrap();

    // 1) Default agy_gateway=false: hits native AgyMock, gateway receives 0 requests
    mock.push(vec![agy_init_line("conv-gw0"), agy_result_line("conv-gw0", "native ok")], Duration::ZERO);
    f.service
  .turn_send(&f.admin, command("turn-gw-off", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "hello native"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded");
    assert_eq!(captured_reqs.lock().unwrap().len(), 0);
    let native_calls_before = mock.calls.lock().unwrap().len();
    assert_eq!(native_calls_before, 1);

    // 2) Enable agy_gateway=true: routes through Gemini sidecar, executes run_code, replays signatures
    f.service
        .features_set(
            &f.admin,
            command("enable-gw", json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}})),
        )
        .await
        .unwrap();
    f.service
  .turn_send(&f.admin, command("turn-gw-on", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "compute 40+2"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded", "{:?}", f.events(&sid, "run.finished"));
    assert_eq!(
        mock.calls.lock().unwrap().len(),
        native_calls_before,
        "native AGY must not be called when agy_gateway=true"
    );

    {
        let reqs = captured_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].0.starts_with("POST /v1beta/models/gemini-4-hydrogen:streamGenerateContent?alt=sse "));
        assert_eq!(reqs[0].1.pointer("/generationConfig/thinkingConfig/thinkingLevel"), Some(&json!("LOW")));
        assert!(reqs[0].1.get("maxOutputTokens").is_none());
        let decls = reqs[0].1.pointer("/tools/0/functionDeclarations").and_then(Value::as_array).unwrap();
        assert!(decls.iter().any(|d| d["name"] == "run_code"));

        // Verify Step 2 replayed exact thoughtSignature & functionResponse with matching id + name
        let step2_contents = reqs[1].1["contents"].as_array().unwrap();
        let model_turn = step2_contents
            .iter()
            .find(|c| {
                c["role"] == "model"
                    && c["parts"].as_array().is_some_and(|p| p.iter().any(|x| x.get("functionCall").is_some()))
            })
            .expect("replayed signed model turn");
        assert_eq!(model_turn["parts"][0]["thoughtSignature"], "sig_t_1");
        assert_eq!(model_turn["parts"][1]["thoughtSignature"], "sig_fc_1");
        assert_eq!(model_turn["parts"][1]["functionCall"]["id"], "gw_call_1");
        let fr_turn = step2_contents
            .iter()
            .find(|c| {
                c["role"] == "user"
                    && c["parts"].as_array().is_some_and(|p| p.iter().any(|x| x.get("functionResponse").is_some()))
            })
            .expect("pure functionResponse user turn");
        assert_eq!(fr_turn["role"], "user");
        let fr_parts = fr_turn["parts"].as_array().unwrap();
        assert!(
            fr_parts.iter().all(|p| p.get("functionResponse").is_some()),
            "Gemini 4 requires functionResponse turn to remain unmixed with text parts: {fr_parts:?}"
        );
        assert_eq!(fr_parts[0]["functionResponse"]["id"], "gw_call_1");
        assert_eq!(fr_parts[0]["functionResponse"]["name"], "run_code");
    }

    // 3) Gateway error with agy_gateway=true: fails directly, NO silent fallback to native AgyMock
    mock.push(vec![agy_init_line("conv-never"), agy_result_line("conv-never", "should not run")], Duration::ZERO);
    f.service
  .turn_send(&f.admin, command("turn-gw-err", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "trigger error"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let third_finish = &f.events(&sid, "run.finished")[2];
    assert_eq!(third_finish["status"], "failed", "{third_finish:?}");
    assert!(third_finish["reason"].as_str().unwrap_or("").contains("AGY_NO_REQUEST"), "{third_finish:?}");
    assert_eq!(mock.calls.lock().unwrap().len(), native_calls_before, "gateway error must not fall back to native AGY");

    server_task.await.unwrap();
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_mid_session_switch_both_directions_and_pins_route_during_turn() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();

    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
  .session_update(
   &f.admin,
   command(
    "switch-agy-sw",
    json!({"session_id": sid, "expected_seq": f.seq(&sid), "patch": {"explicit_model": "agy/gemini-4-hydrogen-low", "thinking": "low"}}),
   ),
  )
  .await
  .unwrap();

    // Turn 1 (agy_gateway=false): native AGY establishes conv-pre-switch
    mock.push(
        vec![agy_init_line("conv-pre-switch"), agy_result_line("conv-pre-switch", "legacy native answer")],
        Duration::ZERO,
    );
    f.service
  .turn_send(&f.admin, command("sw-t1", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "first question on native"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-pre-switch"));

    // Flip agy_gateway: off -> on
    f.service
        .features_set(
            &f.admin,
            command("sw-on", json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}})),
        )
        .await
        .unwrap();

    let store_for_mid_flip = f.service.store.clone();
    let sid_for_mid_flip = sid.clone();
    let gw_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let gw_reqs_clone = Arc::clone(&gw_reqs);

    let server_task = tokio::spawn(async move {
        for step_idx in 0..2usize {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let hdr_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let content_len: usize = hdr_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_len {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            }
            let body_json: Value = serde_json::from_slice(&buf[header_end..header_end + content_len]).unwrap();
            gw_reqs_clone.lock().unwrap().push(body_json);

            if step_idx == 0 {
                // Mid-turn flip: change session features_json in DB to agy_gateway=false BEFORE Step 2 of the same turn!
                let sid_db = sid_for_mid_flip.clone();
                store_for_mid_flip
                    .write_with(move |tx, _| {
                        let mut feat = HarnessFeatures::default();
                        feat.agy_gateway = false;
                        let raw = serde_json::to_string(&feat)?;
                        tx.execute("UPDATE session SET features_json=?1 WHERE id=?2", (&raw, &sid_db))?;
                        Ok(())
                    })
                    .unwrap();

                let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"sw_call_1\",\"name\":\"run_code\",\"args\":{\"code\":\"return 7 * 6;\",\"rationale\":\"compute product of seven and six\"}},\"thoughtSignature\":\"sig_sw_1\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":300,\"cachedContentTokenCount\":0,\"candidatesTokenCount\":10,\"thoughtsTokenCount\":5}}\n\n";
                let resp = format!(
     "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
     sse.len(),
     sse
    );
                sock.write_all(resp.as_bytes()).await.unwrap();
            } else {
                let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Gateway computed 42\",\"thoughtSignature\":\"sig_sw_2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":380,\"cachedContentTokenCount\":260,\"candidatesTokenCount\":8,\"thoughtsTokenCount\":4}}\n\n";
                let resp = format!(
     "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
     sse.len(),
     sse
    );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        }
    });

    // Turn 2: starts with agy_gateway=true; mid-turn DB flip must NOT divert Step 2 to AgyMock!
    f.service
  .turn_send(&f.admin, command("sw-t2", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "multiply 7 and 6 on gateway"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[1]["status"], "succeeded");
    assert_eq!(
        mock.calls.lock().unwrap().len(),
        1,
        "Step 2 must stay pinned on agy_gateway despite mid-turn flag flip"
    );

    {
        let reqs = gw_reqs.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        // Pre-switch Turn 1 assistant text is present as plain text, while Turn 2 Step 1 signed call is replayed verbatim on Step 2
        let step2_contents = reqs[1]["contents"].as_array().unwrap();
        assert_eq!(step2_contents[1]["role"], "model");
        assert_eq!(step2_contents[1]["parts"][0]["text"], "legacy native answer");
        let gw_model_turn = &step2_contents[3];
        assert_eq!(gw_model_turn["parts"][0]["thoughtSignature"], "sig_sw_1");
        assert_eq!(step2_contents[4]["parts"][0]["functionResponse"]["id"], "sw_call_1");
    }
    assert!(
        f.events(&sid, "provider.warning")
            .iter()
            .any(|w| w["code"] == "AGY_ROUTE_SWITCH" && w["direction"] == "off_to_on"),
        "expected off_to_on AGY_ROUTE_SWITCH warning"
    );

    // Turn 3 (on -> off: agy_gateway is now false): must NOT resume conv-pre-switch, and must prepend gateway summary!
    mock.push(
        vec![agy_init_line("conv-fresh-after-gw"), agy_result_line("conv-fresh-after-gw", "back on native ok")],
        Duration::ZERO,
    );
    f.service
  .turn_send(&f.admin, command("sw-t3", json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": "continue on native cli"}]})))
  .await
  .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[2]["status"], "succeeded");

    let t3_argv = mock.last_argv();
    assert!(
        !t3_argv.contains("conv-pre-switch"),
        "on->off switch must open a fresh CLI conversation instead of resuming stale conv-pre-switch: {t3_argv}"
    );
    let t3_stdin_raw = mock.stdin.lock().unwrap().last().cloned().unwrap_or_default();
    let t3_stdin_json: Value = serde_json::from_str(t3_stdin_raw.trim()).expect("valid agy stdin json");
    let t3_prompt = t3_stdin_json["message"]["content"].as_str().unwrap_or_default();
    assert!(
        t3_prompt.starts_with("[AGY Gateway Route-Switch Summary]"),
        "expected gateway summary prefix in first native prompt: {t3_prompt}"
    );
    assert!(t3_prompt.contains("Gateway computed 42"), "expected gateway assistant answer in summary: {t3_prompt}");
    assert!(t3_prompt.ends_with("continue on native cli"), "expected current user prompt after summary: {t3_prompt}");
    assert!(
        f.events(&sid, "provider.warning")
            .iter()
            .any(|w| w["code"] == "AGY_ROUTE_SWITCH" && w["direction"] == "on_to_off"),
        "expected on_to_off AGY_ROUTE_SWITCH warning"
    );
    assert_eq!(load_backend_resume(&f.service.store, "agy", &sid).unwrap().as_deref(), Some("conv-fresh-after-gw"));

    server_task.await.unwrap();
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_native_gets_the_turns_another_backend_answered() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        mock.clone(),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    let mut prompts = Vec::new();
    for (n, (model, text, answer)) in [
        ("test/one", "the codeword is PINEAPPLE", "API_ANSWER_1"),
        ("agy/gemini-4-hydrogen-low", "first question for agy", "AGY_ANSWER_1"),
        ("test/one", "the codeword is now MANGO", "API_ANSWER_2"),
        ("agy/gemini-4-hydrogen-low", "second question for agy", "AGY_ANSWER_2"),
    ]
    .into_iter()
    .enumerate()
    {
        f.service
            .session_update(
                &f.admin,
                command(
                    &format!("agy-use-{n}"),
                    json!({"session_id": sid, "expected_seq": f.seq(&sid),
    "patch": {"explicit_model": model, "thinking": "low"}}),
                ),
            )
            .await
            .unwrap();
        let native = model.starts_with("agy/");
        if native {
            mock.push(vec![agy_init_line("conv-switch"), agy_result_line("conv-switch", answer)], Duration::ZERO);
        } else {
            f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: answer.into() }]);
        }
        f.service
            .turn_send(
                &f.admin,
                command(
                    &format!("agy-send-{n}"),
                    json!({"session_id": sid, "skip_prefetch": true, "content": [{"type": "text", "text": text}]}),
                ),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while f.events(&sid, "run.finished").len() <= n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(f.events(&sid, "run.finished")[n]["status"], "succeeded");
        if native {
            let raw = mock.stdin.lock().unwrap().last().cloned().unwrap_or_default();
            let stdin: Value = serde_json::from_str(raw.trim()).expect("valid agy stdin json");
            prompts.push(stdin["message"]["content"].as_str().unwrap_or_default().to_owned());
        }
    }
    // A new conversation gets the whole history; a resumed one only what it missed.
    assert!(
        prompts[0].contains("User: the codeword is PINEAPPLE") && prompts[0].contains("Assistant: API_ANSWER_1"),
        "{prompts:?}"
    );
    assert!(prompts[0].ends_with("first question for agy"), "{prompts:?}");
    assert!(mock.last_argv().contains("conv-switch"), "the native conversation is kept: {}", mock.last_argv());
    assert!(
        prompts[1].contains("User: the codeword is now MANGO") && prompts[1].contains("Assistant: API_ANSWER_2"),
        "{prompts:?}"
    );
    assert!(!prompts[1].contains("PINEAPPLE"), "{prompts:?}");
    assert!(prompts[1].ends_with("second question for agy"), "{prompts:?}");
    bridge.shutdown(Duration::from_secs(1)).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_prefetch_uses_parent_session_flag_with_isolated_classifier_id() {
    use harness_runtime::prefetch::{HotFile, PrefetchDecision, PrefetchPrompt};
    use harness_runtime::tier_router::ResolvedModelTarget;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();

    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));

    let sid = f.create();
    f.service
        .features_set(
            &f.admin,
            command(
                "pf-gw-on",
                json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true, "enable_prefetch": true}}),
            ),
        )
        .await
        .unwrap();

    let gw_hit = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let gw_hit_clone = Arc::clone(&gw_hit);
    let server_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = sock.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        gw_hit_clone.fetch_add(1, Ordering::SeqCst);
        let sse = "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"{\\\"action\\\":\\\"pass\\\"}\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":80,\"candidatesTokenCount\":5}}\n\n";
        let resp = format!(
   "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
   sse.len(),
   sse
  );
        sock.write_all(resp.as_bytes()).await.unwrap();
    });

    let pf = ProviderPrefetchModel {
        registry: Arc::clone(&f.service.registry),
        session_id: sid.clone(),
        workspace_root: f._dir.path().to_path_buf(),
        timings: Default::default(),
        tool_runner: None,
    };
    let prompt = PrefetchPrompt {
        user_text: "inspect src/lib.rs with enough tokens to run classifier".to_owned(),
        hot_files: vec![HotFile { path: "src/lib.rs".to_owned(), current_blob_hash: "a".repeat(64) }],
        ledger_and_notes: String::new(),
        recent_text_turns: Vec::new(),
        recent_tool_outputs: Vec::new(),
        target: ResolvedModelTarget {
            tier: Tier::Low,
            provider_id: ProviderId::new("agy"),
            model_id: "gemini-4-hydrogen-low".to_owned(),
            alias: Some("agy/gemini-4-hydrogen-low".to_owned()),
            thinking: ThinkingLevel::Off,
        },
    };

    let decision = pf.decide_low(prompt).await.expect("prefetch decide_low");
    assert!(matches!(decision, PrefetchDecision::Pass), "{decision:?}");
    assert_eq!(
        gw_hit.load(Ordering::SeqCst),
        1,
        "prefetch must route through agy_gateway when parent session enabled it"
    );
    assert_eq!(
        mock.calls.lock().unwrap().len(),
        0,
        "native AgyMock must not be invoked by prefetch when agy_gateway=true"
    );
    // Verify main session cache_keepalive map was NOT polluted by the temporary *-prefetch-* session_id
    assert!(!f.service.registry.cache_keepalive.native.lock().unwrap().contains_key(&sid));

    server_task.await.unwrap();
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn fallback_cache_expiry_uses_actual_agy_backend_and_survives_restart() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, mock.clone());
    let sid = f.create();
    f.service.registry.configure_catalog(
        f._dir.path().join("config.json"),
        vec![harness_providers::catalog::ProviderConfig {
            id: "test".into(),
            kind: "anthropic".into(),
            base_url: "http://127.0.0.1:1".into(),
            api_key_env: "PATH".into(),
            models: vec!["one".into()],
            ..Default::default()
        }],
    );
    f.service.registry.set_test_availability("test", false);
    f.service.registry.set_test_availability("agy", true);
    f.service.registry.register(ProviderEntry {
        id: "test".into(),
        kind: "claude-bridge".into(),
        base_url: "cli://fixture".into(),
        models: vec!["one".into()],
        has_key: true,
        provider: None,
    });
    f.service.store.write_with(|tx,_|{tx.execute("UPDATE tier_binding SET fallback_provider_id='agy',fallback_model_id='gemini-4-hydrogen-low',fallback_thinking='low'",[])?;Ok(())}).unwrap();
    mock.push(vec![agy_init_line("cache-agy"), agy_result_line("cache-agy", "fallback answer")], Duration::ZERO);
    f.service
        .turn_send(
            &f.admin,
            command(
                "cache-fallback",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"answer"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded", "{:?}", f.events(&sid, "run.finished"));
    let raw: String = f
        .service
        .store
        .read_with(|c| {
            Ok(c.query_row("SELECT value_json FROM meta WHERE key=?1", [format!("cache_activity:{sid}")], |r| {
                r.get(0)
            })?)
        })
        .unwrap();
    let record: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(record["provider_id"], "agy");
    assert_eq!(record["expires_at_ms"].as_i64().unwrap() - record["at_ms"].as_i64().unwrap(), 300_000);
    let ttl = f.service.usage_get(json!({"session_id":sid})).unwrap()["cache_ttl_remaining_ms"].as_i64().unwrap();
    assert!(ttl > 290_000 && ttl <= 300_000, "{ttl}");
    let restored = f.restart();
    assert_eq!(restored.usage_get(json!({"session_id":sid})).unwrap()["cache_backend"], "agy");
}

// run_code 说明里的每个示例都在真实沙箱和宿主工具上跑一遍，防止说明与接口脱节。
// Every example in the run_code description runs against the real sandbox and host helpers.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_description_examples_execute_against_real_helpers() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/util.mjs"), "export function a() {}\nexport async function b() {}\n").unwrap();
    std::fs::write(root.join("src/config.mjs"), "export default {\n  timeout: 30,\n};\n").unwrap();
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        Arc::new(Mutex::new({
            let mut feat = HarnessFeatures::ultra_saver();
            feat.enable_rationale = false;
            feat
        })),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let desc = harness_types::features::RUN_CODE_DESCRIPTION;
    let blocks: Vec<&str> = desc.split("```js\n").skip(1).map(|b| b.split("\n```").next().unwrap()).collect();
    assert_eq!(blocks.len(), 2, "description examples changed; update this test");
    let expect = ["files 2, functions 2", "leftovers 0"];
    for (i, code) in blocks.iter().enumerate() {
        let res = runner
            .execute(
                CallId::new(format!("example-{i}")),
                "run_code".into(),
                json!({"code": code, "timeout_ms": 60000}),
                CancellationToken::new(),
            )
            .await;
        assert!(!res.is_error, "example {} failed: {}", i + 1, res.output);
        assert!(res.output.contains(expect[i]), "example {} output: {}", i + 1, res.output);
    }
    assert!(std::fs::read_to_string(root.join("src/config.mjs")).unwrap().contains("timeout: 60"));
}

// D0: run_code v2 行为范式说明里的每个示例也在真实沙箱和宿主工具上跑一遍，并校验三套 Schema 一致性。
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_run_code_host_evidence_slice_enforces_session_ownership_bounds_and_integrity() {
    let f = Fixture::new();
    let sid_a = f.create();
    let sid_b = f
        .service
        .session_create(
            &f.admin,
            command(
                "create-sess-b-ev",
                json!({
                    "workspace_id": "isolated",
                    "policy_id": "auto_approve",
                    "features_override": { "enable_rationale": false }
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft
    }));
    let runner_a = SessionToolRunner::new(
        sid_a.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let runner_b = SessionToolRunner::new(
        sid_b.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat,
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let res_a = runner_a
        .execute(
            CallId::new("ev-a-1"),
            "run_code".into(),
            json!({
                "code": r#"
                    const b = await h.bash(
                        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Write('汉字边界测试-' + ('Z' * 9000))",
                        { shell: "power_shell" }
                    );
                    // "汉" is 0..3, "字" is 3..6. limit=5 snaps back to 3 ("汉").
                    const utf8Slice = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 5 });
                    const clippedSlice = await h.evidence_slice({ ref: b.output_ref.blake3, offset: 0, limit: 12000 });
                    let oobErr = null;
                    try {
                        await h.evidence_slice({ ref: b.output_ref, offset: 99999, limit: 10 });
                    } catch (e) {
                        oobErr = e.message;
                    }
                    return {
                        hash: b.output_ref.blake3,
                        utf8Text: utf8Slice.text,
                        utf8Len: utf8Slice.len,
                        clipped: clippedSlice.clipped,
                        clippedLen: clippedSlice.len,
                        truncated: clippedSlice.truncated,
                        oobErr,
                    };
                "#,
                "timeout_ms": 30000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res_a.is_error, "res_a failed: {}", res_a.output);
    let out_a: Value = serde_json::from_str(&res_a.output).unwrap();
    let val_a = &out_a["value"];
    assert_eq!(val_a["utf8Text"], "汉");
    assert_eq!(val_a["utf8Len"], 3);
    assert_eq!(val_a["clipped"], true);
    assert_eq!(val_a["clippedLen"], 8192);
    assert_eq!(val_a["truncated"], false);
    assert!(val_a["oobErr"].as_str().unwrap().contains("OUT_OF_BOUNDS"));

    let blob_hash = val_a["hash"].as_str().unwrap().to_owned();

    // Session B must be denied with the exact same error as a nonexistent hash
    let res_b = runner_b
        .execute(
            CallId::new("ev-b-1"),
            "run_code".into(),
            json!({
                "code": format!(r#"
                    let cross = null;
                    let missing = null;
                    try {{
                        await h.evidence_slice({{ ref: "{blob_hash}", offset: 0, limit: 32 }});
                    }} catch (e) {{
                        cross = {{ code: e.code, message: e.message }};
                    }}
                    try {{
                        await h.evidence_slice({{ ref: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", offset: 0, limit: 32 }});
                    }} catch (e) {{
                        missing = {{ code: e.code, message: e.message }};
                    }}
                    return {{ cross, missing }};
                "#),
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res_b.is_error, "res_b failed: {}", res_b.output);
    let out_b: Value = serde_json::from_str(&res_b.output).unwrap();
    let val_b = &out_b["value"];
    assert_eq!(val_b["cross"]["code"], "PERMISSION_DENIED");
    assert_eq!(val_b["cross"], val_b["missing"]);
    drop(runner_a);
    drop(runner_b);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn p3_server_targeted_verify_toggle_byte_stability_and_evidence_slice_recovery() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(
        root.join("mock_pytest.js"),
        r#"
console.log("============================= test session starts =============================");
console.log("rootdir: D:\\repo");
console.log("collected 2 items\n");
console.log("tests\\pkg\\test_tv.py::test_fixed PASSED                                 [ 50%]");
console.log("tests\\pkg\\test_tv.py::test_regressed FAILED                              [100%]\n");
console.log("================================== FAILURES ===================================");
console.log("________________________________ test_regressed _______________________________");
console.log("E       AssertionError: regressed");
console.log("tests\\pkg\\test_tv.py:12: AssertionError");
console.log("=========================== short test summary info ===========================");
console.log("FAILED tests\\pkg\\test_tv.py::test_regressed - AssertionError: regressed");
console.log("========================= 1 failed, 1 passed in 0.05s =========================");
process.exit(1);
"#,
    )
    .unwrap();
    if cfg!(windows) {
        std::fs::write(
            root.join("pytest.cmd"),
            "@echo off
node mock_pytest.js %*
",
        )
        .unwrap();
    } else {
        std::fs::write(root.join("pytest"), "#!/bin/sh\nexec node mock_pytest.js \"$@\"\n").unwrap();
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("pytest"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // 1. Flag off: schema byte-identical & verify_targets rejected
    let off_a = serde_json::to_string(&tool_surface_for_features(&HarnessFeatures::vanilla_classic())).unwrap();
    let mut off_b_feat = HarnessFeatures::vanilla_classic();
    off_b_feat.targeted_verify = false;
    let off_b = serde_json::to_string(&tool_surface_for_features(&off_b_feat)).unwrap();
    assert_eq!(off_a, off_b);

    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft.targeted_verify = false;
        ft
    }));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let res_off = runner
        .execute(
            CallId::new("p3-srv-off"),
            "verify_targets".into(),
            json!({ "targets": ["tests/pkg/test_tv.py::test_fixed"] }),
            CancellationToken::new(),
        )
        .await;
    assert!(res_off.is_error);
    assert!(res_off.output.contains("CAPABILITY_UNSUPPORTED"));

    let bin = if cfg!(windows) { ".\\pytest.cmd" } else { "./pytest" };

    runner.gateway.lock().unwrap().set_pytest_bin(Some(bin.into()));
    // 2. Flag on: run_code h.verify_targets + h.evidence_slice recovery
    feat.lock().unwrap().targeted_verify = true;
    let res_on = runner
        .execute(
            CallId::new("p3-srv-on"),
            "run_code".into(),
            json!({
                "code": r#"
                    const v = await h.verify_targets({
                        targets: ["tests/pkg/test_tv.py::test_fixed", "tests/pkg/test_tv.py::test_regressed"],
                        baseline_failures: ["tests/pkg/test_tv.py::test_fixed"]
                    });
                    const s = await h.evidence_slice({ ref: v.evidence_ref, offset: 0, limit: 8192 });
                    return { v, sliceText: s.text };
                "#,
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res_on.is_error, "res_on failed: {}", res_on.output);
    let out_on: Value = serde_json::from_str(&res_on.output).unwrap();
    let v = &out_on["value"]["v"];
    assert_eq!(v["status"], "failed");
    assert_eq!(v["scope"], "targeted");
    assert_eq!(v["is_full_suite"], false);
    assert_eq!(v["baseline"], "known");
    assert_eq!(v["new_failures"], json!(["tests/pkg/test_tv.py::test_regressed"]));
    assert_eq!(v["baseline_changes"]["turned_green"], json!(["tests/pkg/test_tv.py::test_fixed"]));
    assert!(out_on["value"]["sliceText"].as_str().unwrap().contains("1 failed, 1 passed in 0.05s"));

    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test]
async fn w11_p3_trace_bundling_and_proof_carrying_patch() {
    use harness_types::features::HarnessFeatures;

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("src/calc.py"), "def div_zero():\n    x = 1\n    return x / 0\n").unwrap();
    std::fs::write(root.join("tests/test_calc.py"), "def test_ok(): pass\n").unwrap();
    std::fs::write(
        root.join("mock_pytest_w11.js"),
        "console.log('============================= test session starts =============================');\nconsole.log('collected 1 item');\nconsole.log('tests/test_calc.py::test_ok PASSED                                        [100%]');\nconsole.log('============================== 1 passed in 0.01s ==============================');\nprocess.exit(0);\n",
    )
    .unwrap();
    let bin = if cfg!(windows) {
        std::fs::write(root.join("pytest_w11.cmd"), "@echo off\r\nnode mock_pytest_w11.js %*\r\n").unwrap();
        ".\\pytest_w11.cmd"
    } else {
        std::fs::write(root.join("pytest_w11.sh"), "#!/bin/sh\nexec node mock_pytest_w11.js \"$@\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root.join("pytest_w11.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        "./pytest_w11.sh"
    };

    // 1. Flags off: patch_proof rejected, bash failure has no trace_bundle
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft.targeted_verify = false;
        ft.trace_bundling = false;
        ft.proof_carrying_patch = false;
        ft
    }));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    let denied = runner
        .execute(
            CallId::new("p3-pp-off"),
            "patch_proof".into(),
            json!({ "action": "create", "paths": ["src/calc.py"] }),
            CancellationToken::new(),
        )
        .await;
    assert!(denied.is_error);
    assert!(denied.output.contains("CAPABILITY_UNSUPPORTED"));

    let fail_cmd = if cfg!(windows) {
        "echo File \"src/calc.py\", line 3, in div_zero 1>&2 && exit /b 1"
    } else {
        "echo '  File \"src/calc.py\", line 3, in div_zero' >&2; exit 1"
    };
    let bash_off = runner
        .execute(CallId::new("p3-tb-off"), "bash".into(), json!({ "cmd": fail_cmd }), CancellationToken::new())
        .await;
    let bash_off_json: Value = serde_json::from_str(&bash_off.output).unwrap();
    assert!(bash_off_json.get("trace_bundle").is_none());

    runner.gateway.lock().unwrap().set_pytest_bin(Some(bin.into()));
    // 2. Flags on: bash failure includes trace_bundle; run_code verify_targets + patch_proof + invalidation
    {
        let mut guard = feat.lock().unwrap();
        guard.targeted_verify = true;
        guard.trace_bundling = true;
        guard.proof_carrying_patch = true;
    }
    let bash_on = runner
        .execute(CallId::new("p3-tb-on"), "bash".into(), json!({ "cmd": fail_cmd }), CancellationToken::new())
        .await;
    let bash_on_json: Value = serde_json::from_str(&bash_on.output).unwrap();
    let tb = &bash_on_json["trace_bundle"];
    assert_eq!(tb["frames"][0]["path"], "src/calc.py");
    assert_eq!(tb["frames"][0]["line"], 3);
    assert!(tb["evidence_ref"]["blake3"].as_str().is_some());

    let rc = runner
        .execute(
            CallId::new("p3-pp-on"),
            "run_code".into(),
            json!({
                "code": r#"
                    const v = await h.verify_targets({ targets: ["tests/test_calc.py::test_ok"],
                        require_exact: true, proof_paths: ["src/calc.py"] });
                    const p = await h.patch_proof({ action: "create", paths: ["src/calc.py"] });
                    const c1 = await h.patch_proof({ action: "verify", patch_id: p.patch_id });
                    return { p, c1, revision: v.revision };
                "#
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!rc.is_error, "run_code failed: {}", rc.output);
    let rc_json: Value = serde_json::from_str(&rc.output).unwrap();
    assert_eq!(rc_json["value"]["revision"]["state"], "bound");
    assert_eq!(rc_json["value"]["revision"]["receipt_id"], rc_json["value"]["p"]["receipt_id"]);
    assert_eq!(rc_json["value"]["p"]["valid"], true, "{}", rc.output);
    assert_eq!(rc_json["value"]["c1"]["valid"], true);
    assert_eq!(rc_json["value"]["c1"]["is_full_suite"], false);

    // Mutate file and verify proof invalidates
    std::fs::write(root.join("src/calc.py"), "def div_zero(): return 1\n").unwrap();
    let patch_id = rc_json["value"]["p"]["patch_id"].as_str().unwrap();
    let c2 = runner
        .execute(
            CallId::new("p3-pp-stale"),
            "patch_proof".into(),
            json!({ "action": "verify", "patch_id": patch_id }),
            CancellationToken::new(),
        )
        .await;
    let c2_json: Value = serde_json::from_str(&c2.output).unwrap();
    assert_eq!(c2_json["valid"], false);
    assert_eq!(c2_json["version_matches"], false);
    assert_eq!(c2_json["stale_files"][0]["path"], "src/calc.py");

    drop(runner);
    f.shutdown().await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1a_evidence_slice_classic_ptc_quota_metering_and_raw_failed_bash() {
    use harness_types::features::{tool_surface_for_features, HarnessFeatures};

    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(
        root.join("fail_big.js"),
        r#"
for (let i = 0; i < 400; i++) {
  console.log("line-" + i + "-padding-to-make-output-large-enough-for-quota-and-tail-testing");
}
console.error("FATAL_TAIL_MARKER: assertion failed at bottom");
process.exit(1);
"#,
    )
    .unwrap();

    let mut classic = HarnessFeatures::balanced();
    classic.enable_rationale = false;
    let surface = tool_surface_for_features(&classic);
    let names: Vec<&str> = surface["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(!names.contains(&"evidence_slice"));

    let feat = Arc::new(Mutex::new(classic));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );

    // Failed bash keeps stdout/stderr and attaches an evidence handle.
    let fail_off = runner
        .execute(
            CallId::new("p1a-fail-off"),
            "bash".into(),
            json!({ "cmd": "node fail_big.js" }),
            CancellationToken::new(),
        )
        .await;
    let val_off: Value = serde_json::from_str(&fail_off.output).unwrap();
    assert_eq!(val_off["status"], "failed");
    assert!(val_off.get("stdout").is_some());
    assert!(val_off.get("stderr").is_some());
    let handle = val_off["evidence_handle"].as_str().unwrap().to_owned();
    assert!(handle.starts_with("evh_"));
    assert!(val_off.get("evidence_hint").is_none(), "classic mode must not emit an unreachable evidence_hint");

    // In PTC (run_code), h.evidence_slice remains reachable.
    let ptc_fail_off = runner
        .execute(
            CallId::new("p1a-ptc-fail-off"),
            "run_code".into(),
            json!({
                "code": r#"return await h.bash("node fail_big.js");"#,
                "maxChars": 50000,
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!ptc_fail_off.is_error, "ptc_fail_off failed: {}", ptc_fail_off.output);
    let ptc_fail_val: Value = serde_json::from_str(&ptc_fail_off.output).unwrap();
    assert!(ptc_fail_val["value"]["stdout"].as_str().is_some_and(|s| s.contains("line-0-")));
    assert!(ptc_fail_val["value"]["stderr"].as_str().is_some_and(|s| s.contains("FATAL_TAIL_MARKER")));
    assert!(ptc_fail_val["value"]["evidence_handle"].as_str().unwrap().starts_with("evh_"));
    assert!(ptc_fail_val["value"]["evidence_hint"].as_str().unwrap().contains("evidence_slice"));

    // 2. Classic evidence_slice tail read + verify result is NOT re-archived into a new handle
    let classic_tail = runner
        .execute(
            CallId::new("p1a-classic-tail"),
            "evidence_slice".into(),
            json!({ "handle": handle, "anchor": "tail", "limit": 256 }),
            CancellationToken::new(),
        )
        .await;
    assert!(!classic_tail.is_error, "classic_tail failed: {}", classic_tail.output);
    let tail_val: Value = serde_json::from_str(&classic_tail.output).unwrap();
    assert_eq!(tail_val["anchor"], "tail");
    assert_eq!(tail_val["available"], true);
    assert_eq!(tail_val["streams_merged_not_interleaved"], true);
    assert!(tail_val["text"].as_str().unwrap().contains("FATAL_TAIL_MARKER"));
    assert!(tail_val.get("evidence_handle").is_none());
    assert!(tail_val.get("output_ref").is_none());

    // 3. PTC h.evidence_slice shares the same session ledger, quota, and metering (even with ref + handle)
    let ptc_head = runner
        .execute(
            CallId::new("p1a-ptc-head"),
            "run_code".into(),
            json!({
                "code": format!(r#"return await h.evidence_slice({{ handle: "{handle}", anchor: "head", offset: 0, limit: 512 }});"#),
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!ptc_head.is_error, "ptc_head failed: {}", ptc_head.output);
    let ptc_val: Value = serde_json::from_str(&ptc_head.output).unwrap();
    assert_eq!(ptc_val["value"]["available"], true);
    assert_eq!(ptc_val["value"]["slice_start"], 0);
    assert_eq!(ptc_val["value"]["slice_end"], 512);

    // Check metering recorded both classic (<=256) and PTC (512) reads
    let usage = f.service.usage_get(json!({ "session_id": sid })).unwrap();
    let total_read = usage["evidence_read"]["total_bytes"].as_u64().unwrap();
    assert!(total_read > 512 && total_read <= 256 + 512, "unexpected total_read: {total_read}");
    assert_eq!(usage["evidence_read"]["call_count"], 2);

    // 4. Exhaust per-handle quota (32 KiB = 4 * 8 KiB) across classic + PTC
    for i in 0..4 {
        let r = runner
            .execute(
                CallId::new(format!("p1a-drain-{i}")),
                "evidence_slice".into(),
                json!({ "handle": handle, "anchor": "head", "offset": 0, "limit": 8192 }),
                CancellationToken::new(),
            )
            .await;
        assert!(!r.is_error, "drain {i} failed: {}", r.output);
    }
    let over_quota = runner
        .execute(
            CallId::new("p1a-over-quota"),
            "run_code".into(),
            json!({
                "code": format!(r#"
                    try {{
                        await h.evidence_slice({{ handle: "{handle}", anchor: "head", offset: 0, limit: 64 }});
                        return {{ denied: false }};
                    }} catch (e) {{
                        return {{ denied: true, code: e.code, message: e.message }};
                    }}
                "#),
                "timeout_ms": 15000
            }),
            CancellationToken::new(),
        )
        .await;
    assert!(!over_quota.is_error);
    let oq_val: Value = serde_json::from_str(&over_quota.output).unwrap();
    assert_eq!(oq_val["value"]["denied"], true);
    assert_eq!(oq_val["value"]["code"], "PERMISSION_DENIED");
    assert!(oq_val["value"]["message"].as_str().unwrap().contains("QUOTA_EXCEEDED"));

    drop(runner);
    f.shutdown().await;
}

#[tokio::test]
async fn p1b_receipt_facts_default_off_and_cache_prefix_stable() {
    use harness_types::features::tool_surface_for_features;
    use harness_types::{FeaturePreset, HarnessFeatures, HarnessFeaturesPatch, ToolSurfaceMode};

    // 1. All presets keep receipt_facts off by default
    assert!(!HarnessFeatures::default().receipt_facts);
    assert!(!HarnessFeatures::ultra_saver().receipt_facts);
    assert!(!HarnessFeatures::balanced().receipt_facts);
    assert!(!HarnessFeatures::vanilla_classic().receipt_facts);
    assert!(!HarnessFeatures::from_preset(FeaturePreset::Balanced).receipt_facts);

    // 2. Enabling receipt_facts only appends a field note to the run_code description;
    //    every other tool definition stays byte-identical (the note is what lets the model use the field).
    let mut off = HarnessFeatures::default();
    let mut on = off.clone();
    on.apply_patch(&HarnessFeaturesPatch { receipt_facts: Some(true), ..Default::default() });
    assert!(on.receipt_facts);
    let same_but_run_code_note = |off: &HarnessFeatures, on: &HarnessFeatures| {
        let a = tool_surface_for_features(off);
        let mut b = tool_surface_for_features(on);
        for (ta, tb) in a["tools"].as_array().unwrap().iter().zip(b["tools"].as_array_mut().unwrap().iter_mut()) {
            if ta["name"] == "run_code" {
                let (da, db) = (ta["description"].as_str().unwrap(), tb["description"].as_str().unwrap());
                assert!(db.starts_with(da) && db.contains("receipt_facts"));
                tb["description"] = ta["description"].clone();
            }
        }
        assert_eq!(a, b);
    };
    same_but_run_code_note(&off, &on);

    off.tool_surface_mode = ToolSurfaceMode::ClassicTools;
    on.tool_surface_mode = ToolSurfaceMode::ClassicTools;
    same_but_run_code_note(&off, &on);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_h_bash_carries_js_additive_fields() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    std::fs::write(root.join("fail.js"), "console.log('collected 1 items');console.log('FAILED tests/t.py::test_x - AssertionError');console.log('==== 1 failed in 0.01s ====');process.exit(1);").unwrap();
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft.trace_bundling = true;
        ft.receipt_facts = true;
        ft
    }));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(
            CallId::new("rc-additive"),
            "run_code".into(),
            json!({ "code": "const r = await h.bash('node fail.js'); return Object.keys(r).sort().join(',');", "timeout_ms": 15000 }),
            CancellationToken::new(),
        )
        .await;
    eprintln!("RUN_CODE_KEYS_OUTPUT={}", res.output);
    assert!(res.output.contains("receipt_facts"), "receipt_facts missing: {}", res.output);
}

async fn run_code_logs_case(code: &str, call: &str) -> (String, Vec<Value>) {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let feat = Arc::new(Mutex::new({
        let mut ft = HarnessFeatures::ultra_saver();
        ft.enable_rationale = false;
        ft
    }));
    let runner = SessionToolRunner::new(
        sid.clone(),
        "isolated".into(),
        root.clone(),
        f.service.store.clone(),
        feat.clone(),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let res = runner
        .execute(
            CallId::new(call),
            "run_code".into(),
            json!({ "code": code, "timeout_ms": 15000 }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.is_error, "{call} failed: {}", res.output);
    let states: Vec<Value> = f
        .events(&sid, "tool.state")
        .into_iter()
        .filter(|p| p["call_id"] == call && p["state"] == "completed")
        .collect();
    f.shutdown().await;
    (res.output, states)
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_code_dropped_logs_reach_model_output() {
    let (out, states) = run_code_logs_case(
        "console.log('x'.repeat(256 * 1024 + 1)); console.error('TAIL_ERROR'); return 1;",
        "rc-logs-dropped",
    )
    .await;
    assert!(
        out.contains("[logs truncated: 1 console calls dropped, including 1 console.error]"),
        "truncation notice missing: {}",
        &out[out.len().saturating_sub(400)..]
    );
    // 审计事件同样要记下丢弃（48ecd8c）/ tool.state must carry the drop counters too.
    assert_eq!(states.len(), 1, "expected one completed tool.state: {states:?}");
    assert_eq!(states[0]["logs_truncated"], true, "{:?}", states[0]);
    assert_eq!(states[0]["dropped_log_calls"], 1);
    assert_eq!(states[0]["dropped_error_calls"], 1);
    let (clean, clean_states) =
        run_code_logs_case("console.log('a'); console.error('b'); return 1;", "rc-logs-clean").await;
    assert!(!clean.contains("logs truncated"), "unexpected notice: {clean}");
    assert_eq!(clean_states.len(), 1, "expected one completed tool.state: {clean_states:?}");
    assert!(clean_states[0].get("logs_truncated").is_none(), "{:?}", clean_states[0]);
}

#[harness_fixture_test::test(flavor = "multi_thread")]
async fn run_code_output_over_cap_is_clipped_and_pageable_without_read_quota() {
    let f = Fixture::new();
    let sid = f.create();
    let root = f.service.resolve_workspace_path("isolated").unwrap();
    let mut ft = HarnessFeatures::ultra_saver();
    ft.enable_rationale = false;
    let runner = SessionToolRunner::new(
        sid,
        "isolated".into(),
        root,
        f.service.store.clone(),
        Arc::new(Mutex::new(ft)),
        Arc::new(Mutex::new("auto_approve".into())),
        f.service.dispatcher.clone(),
        f.service.permissions.clone(),
    );
    let code = "console.log('HEAD'); for (let i = 0; i < 400; i++) console.log('汉字行-' + i + '汉'.repeat(100)); console.log('TAIL');";
    let res = runner
        .execute(CallId::new("cap-1"), "run_code".into(), json!({ "code": code }), CancellationToken::new())
        .await;
    assert!(!res.is_error, "{}", res.output);
    let val: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(val["output_truncated"], true);
    let text = val["output"].as_str().unwrap();
    assert!(text.starts_with("HEAD") && text.trim_end().ends_with("TAIL"), "{text}");
    assert!(text.chars().count() < 8_600, "{}", text.chars().count());
    let handle = text.split("handle: \"").nth(1).unwrap().split('"').next().unwrap();

    // 读回量远超普通证据的 64KB 会话配额 / Read back far past the 64KB session quota.
    let page = format!(
        "let offset = 0, pages = 0, size = 0; for (;;) {{ const r = await h.evidence_slice({{ handle: '{handle}', offset, limit: 8192 }}); pages++; size = r.captured_bytes; if (!r.has_more) break; offset = r.next_offset; }} for (let i = 0; i < 4; i++) {{ for (let o = 0; o < size - 8192; o += 8192) await h.evidence_slice({{ handle: '{handle}', offset: 0, limit: 8192 }}); }} return {{ pages, size }};"
    );
    let res = runner
        .execute(CallId::new("cap-2"), "run_code".into(), json!({ "code": page }), CancellationToken::new())
        .await;
    assert!(!res.is_error, "{}", res.output);
    let val: Value = serde_json::from_str(&res.output).unwrap();
    assert!(val["value"]["size"].as_u64().unwrap() > 40_000, "{val}");

    // 分页读回不占普通证据的会话配额 / Paging must not consume the ordinary evidence quota.
    let res = runner
        .execute(
            CallId::new("cap-ref"),
            "run_code".into(),
            json!({ "code": r#"const b = await h.bash("node -e \"console.log('z'.repeat(20000))\""); const a = await h.evidence_slice({ ref: b.output_ref, offset: 0, limit: 100 }); const c = await h.evidence_slice({ handle: b.evidence_handle, offset: 0, limit: 100 }); return a.text.length + c.text.length;"# }),
            CancellationToken::new(),
        )
        .await;
    let val: Value = serde_json::from_str(&res.output).unwrap();
    assert_eq!(val["value"], 200, "{}", res.output);

    // maxChars 放宽后不截断 / A larger maxChars leaves output intact.
    let res = runner
        .execute(
            CallId::new("cap-3"),
            "run_code".into(),
            json!({ "code": "console.log('x'.repeat(20000));", "maxChars": 50000 }),
            CancellationToken::new(),
        )
        .await;
    assert!(!res.output.contains("output_truncated"), "{}", res.output.len());

    // 失败路径同样限长 / The failure path is capped too.
    let res = runner
        .execute(
            CallId::new("cap-4"),
            "run_code".into(),
            json!({ "code": "console.log('y'.repeat(20000)); throw new Error('boom');" }),
            CancellationToken::new(),
        )
        .await;
    assert!(res.is_error && res.output.contains("output_truncated") && res.output.contains("boom"));
    assert!(res.output.len() < 10_000, "{}", res.output.len());
}

/// Synthetic ChatGPT provider; no network, subscription SDK or keeper socket.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_native_deployer_continues_one_run_after_writer_handoff() {
    let f = Fixture::new();
    let test_provider = || ProviderEntry {
        id: "test".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec!["one".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    };
    let old = &f.service;
    old.registry.register(test_provider());
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let releases = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let queued = releases.clone();
    let weak = Arc::downgrade(old);
    old.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let weak = weak.clone();
        let queued = queued.clone();
        Box::pin(async move {
            weak.upgrade().unwrap().hot_arm_session(&sid, 43).await?;
            queued.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"ok":true,"status":"queued","deploy_id":43}))
        })
    });
    let workspace = f._dir.path().join("native-hot-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = old
        .session_create(
            &f.admin,
            command(
                "native-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "baseline_tier":"low",
                    "features_override":{"tool_surface_mode":"classic_tools","enable_rationale":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().extend([
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("write-once"),
                name: "write".into(),
                input: json!({"path":"written.txt", "content":"synthetic once"}),
            },
            ModelEvent::ToolCall {
                call_id: CallId::new("deploy-once"),
                name: "deploy_hot".into(),
                input: json!({"release_dir": f._dir.path()}),
            },
        ],
        vec![ModelEvent::TextDelta { text: "continued after cutover".into() }],
    ]);
    old.turn_send(
        &f.admin,
        command(
            "native-send",
            json!({
                "session_id":sid, "content":[{"type":"text","text":"write and deploy"}], "skip_prefetch":true
            }),
        ),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while releases.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("native deploy tool did not arm its own run");
    let gate = crate::HotWriteGate::default();
    let manifest = old.hot_fence_manifest(43, &gate).await.unwrap();
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!(packed["native_turns"].as_array().unwrap().len(), 1);
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "old brain sent a follow-up after arming");
    old.hot_commit_detach(43, &manifest).await.unwrap();

    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(test_provider());
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    registry.agy_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("must not replay deploy".into()) }));
    let new = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(new.clone());
    assert!(new.registry.get_provider("chatgpt").is_none(), "the successor skipped cold initialization");
    new.hot_bind_manifest(&manifest).await.unwrap();
    let builtin =
        new.registry.get_provider("chatgpt").expect("the ChatGPT route must exist before GO, not after discovery");
    assert_eq!(builtin.kind, "chatgpt");
    assert!(builtin.provider.is_some());
    assert!(
        new.registry.initial_provider_check("chatgpt").is_none(),
        "adopted native turns must not wait for network discovery"
    );
    new.hot_attach_after_go(&manifest).await.unwrap();
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "request before serving acknowledgment");
    let verdict = "synthetic switched to new brain";
    new.hot_resume_native(43, Some(&sid), Some(verdict)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("adopted native turn did not finish");
    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].run_id, reqs[0].run_id);
    assert_ne!(reqs[1].step_id, reqs[0].step_id);
    let input = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(input.contains("deploy-once") && input.contains("queued") && input.contains(verdict), "{input}");
    assert_eq!(releases.load(Ordering::SeqCst), 1);
    assert_eq!(f.events(&sid, "run.started").len(), 1);
    assert_eq!(f.events(&sid, "run.finished").len(), 1);
    assert_eq!(std::fs::read_to_string(workspace.join("written.txt")).unwrap(), "synthetic once");
    assert_eq!(
        f.events(&sid, "tool.state")
            .iter()
            .filter(|event| event["call_id"] == "write-once" && event["state"] == "completed")
            .count(),
        1
    );
}

/// A hot switch adopts a run that a job notice started. The new worker must not queue that same
/// notice again: the run would end early for it, and nothing would start the next one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_adopted_notification_turn_is_not_queued_again() {
    let f = Fixture::new();
    let test_provider = || ProviderEntry {
        id: "test".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec!["one".into()],
        has_key: true,
        provider: Some(f.model.clone()),
    };
    let old = &f.service;
    old.registry.register(test_provider());
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let armed = Arc::new(AtomicBool::new(false));
    let (weak, armed_tool) = (Arc::downgrade(old), armed.clone());
    old.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let (weak, armed) = (weak.clone(), armed_tool.clone());
        Box::pin(async move {
            weak.upgrade().unwrap().hot_arm_session(&sid, 47).await?;
            armed.store(true, Ordering::Release);
            Ok(json!({"ok":true,"status":"queued","deploy_id":47}))
        })
    });
    let workspace = f._dir.path().join("notice-hot-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = old
        .session_create(
            &f.admin,
            command(
                "notice-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "baseline_tier":"low",
                    "features_override":{"tool_surface_mode":"classic_tools","enable_rationale":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().extend([
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("deploy-once"),
            name: "deploy_hot".into(),
            input: json!({"release_dir": f._dir.path()}),
        }],
        vec![ModelEvent::ToolCall {
            call_id: CallId::new("write-after"),
            name: "write".into(),
            input: json!({"path":"after.txt", "content":"after cutover"}),
        }],
        vec![ModelEvent::TextDelta { text: "finished the work".into() }],
    ]);
    let payload = json!({"job_id":"hit","job_kind":"daemon","status":"succeeded","summary":"hit finished"}).to_string();
    old.store.enqueue_job_notification("notif-daemon-hit", &sid, "daemon", &payload, auth::now_ms()).unwrap();
    let runner = old.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !armed.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the notice did not start a run");
    let manifest = old.hot_fence_manifest(47, &crate::HotWriteGate::default()).await.unwrap();
    old.hot_commit_detach(47, &manifest).await.unwrap();

    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(test_provider());
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let new = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(new.clone());
    new.hot_bind_manifest(&manifest).await.unwrap();
    new.hot_attach_after_go(&manifest).await.unwrap();
    // Let the new worker look at the undelivered notice while the adopted run is still parked.
    tokio::time::sleep(Duration::from_millis(300)).await;
    new.hot_resume_native(47, Some(&sid), Some("switched")).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the adopted run did not finish");
    let finished = f.events(&sid, "run.finished");
    assert_ne!(finished[0]["reason"], "batch_boundary", "{finished:?}");
    assert_eq!(finished[0]["pending_input_ids"], json!([]));
    assert_eq!(f.model.requests.lock().unwrap().len(), 3, "the adopted run stopped before its work was done");
    assert!(old.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty());

    // The receipt is released with the run: a later notice still gets its turn.
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "saw the next one".into() }]);
    new.store.enqueue_job_notification("notif-daemon-next", &sid, "daemon", &payload, auth::now_ms()).unwrap();
    let runner = new.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a later notice did not start a run");
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_persistent_success_queues_exactly_one_fresh_turn() {
    exercise_persistent_hot_verdict(true).await;
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_persistent_failed_switch_resumes_original_turn_with_no_cue() {
    exercise_persistent_hot_verdict(false).await;
}

async fn exercise_persistent_hot_verdict(switched: bool) {
    let f = Fixture::new();
    let model_id = harness_providers::chatgpt::persistent::MODEL;
    let provider = || ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model_id.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    };
    let old = &f.service;
    old.registry.register(provider());
    old.registry.chatgpt.set_test_account("persistent-owner");
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let queued = Arc::new(AtomicBool::new(false));
    let queued_tool = queued.clone();
    let model = f.model.clone();
    let weak = Arc::downgrade(old);
    old.registry.agy_mcp().set_hot_deployer(move |sid, _| {
        let (weak, queued, model) = (weak.clone(), queued_tool.clone(), model.clone());
        Box::pin(async move {
            let service = weak.upgrade().unwrap();
            let run = model.requests.lock().unwrap()[0].run_id.clone();
            service.registry.chatgpt.pin_test_persistent_run(run.as_str());
            service.hot_arm_session(&sid, 59).await?;
            queued.store(true, Ordering::Release);
            Ok(json!({"ok":true,"status":"queued","deploy_id":59}))
        })
    });
    let workspace = f._dir.path().join("persistent-hot-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = old
        .session_create(
            &f.admin,
            command(
                "persistent-hot-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "thinking":"persistent",
                    "explicit_model":format!("chatgpt/{model_id}"),
                    "features_override":{"tool_surface_mode":"classic_tools","enable_prefetch":false,
                        "enable_rationale":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().extend([
        vec![
            ModelEvent::ToolCall {
                call_id: CallId::new("persistent-write"),
                name: "write".into(),
                input: json!({"path":"written.txt","content":"exactly once"}),
            },
            ModelEvent::ToolCall {
                call_id: CallId::new("persistent-deploy"),
                name: "deploy_hot".into(),
                input: json!({"release_dir":f._dir.path()}),
            },
        ],
        vec![ModelEvent::TextDelta { text: "done".into() }],
    ]);
    old.turn_send(
        &f.admin,
        command(
            "persistent-hot-send",
            json!({
                "session_id":sid,"content":[{"type":"text","text":"write and deploy"}],"skip_prefetch":true
            }),
        ),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !queued.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let gate = crate::HotWriteGate::default();
    let manifest = old.hot_fence_manifest(59, &gate).await.unwrap();
    let packed: Value = serde_json::from_slice(&manifest).unwrap();
    assert!(packed["native_turns"][0]["persistent"].is_object());
    assert_eq!(f.model.requests.lock().unwrap().len(), 1);
    old.hot_commit_detach(59, &manifest).await.unwrap();
    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.register(provider());
    registry.chatgpt.set_test_account("persistent-owner");
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    registry.agy_mcp().set_hot_deployer(|_, _| Box::pin(async { Err("must not replay deploy".into()) }));
    let new = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(new.clone());
    new.hot_bind_manifest(&manifest).await.unwrap();
    new.hot_attach_after_go(&manifest).await.unwrap();
    // Production GO primes the genuine native route; keep this acceptance offline.
    new.registry.register(provider());
    assert_eq!(f.model.requests.lock().unwrap().len(), 1, "no request until the keeper verdict");
    let line =
        if switched { "[部署 59] 已切换到 next。" } else { "[部署 59] 未切换：candidate refused。" };
    new.hot_resume_native(59, Some(&sid), Some(line)).await.unwrap();
    new.hot_resume_native(59, Some(&sid), Some(line)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").len() < if switched { 2 } else { 1 } {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "no terminal result: {:?}, pending: {:?}",
            f.events(&sid, "run.finished"),
            old.store
                .list_undelivered_job_notifications(Some(&sid))
                .unwrap()
                .iter()
                .map(|r| r.kind.clone())
                .collect::<Vec<_>>()
        )
    });
    let reqs = f.model.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2, "exactly one next request");
    assert_eq!(reqs[0].thinking, ThinkingLevel::Persistent);
    assert_eq!(reqs[1].thinking, ThinkingLevel::Persistent);
    assert_eq!(reqs[0].run_id != reqs[1].run_id, switched);
    let next = serde_json::to_string(&reqs[1].messages).unwrap();
    assert_eq!(next.contains("不要重跑已执行的工具"), switched);
    assert_eq!(
        f.events(&sid, "tool.state")
            .iter()
            .filter(|e| e["call_id"] == "persistent-write" && e["state"] == "completed")
            .count(),
        1
    );
    assert_eq!(std::fs::read_to_string(workspace.join("written.txt")).unwrap(), "exactly once");
}

/// A deploy.continue cue that is woken before its source terminal is durable must still be
/// delivered once the terminal lands, even when nothing wakes the worker again.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_continue_retries_when_terminal_not_yet_durable() {
    let f = Fixture::new();
    let model_id = harness_providers::chatgpt::persistent::MODEL;
    let svc = &f.service;
    svc.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model_id.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    svc.registry.chatgpt.set_test_account("persistent-owner");
    let workspace = f._dir.path().join("late-terminal-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = svc
        .session_create(
            &f.admin,
            command(
                "late-terminal-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "thinking":"persistent",
                    "explicit_model":format!("chatgpt/{model_id}"),
                    "features_override":{"tool_surface_mode":"classic_tools","enable_prefetch":false,
                        "enable_rationale":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "continued".into() }]);
    let run = "run_late_terminal";
    let notification = format!("deploy.continue:{run}");
    let payload = json!({"job_id":notification,"job_kind":"deploy.continue","status":"ready",
        "summary":"[deploy] continue","source_run":run,"account":svc.registry.chatgpt.current_account_key()});
    svc.store
        .enqueue_job_notification(&notification, &sid, "deploy.continue", &payload.to_string(), auth::now_ms())
        .unwrap();
    let runner = svc.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    // The first worker round sees no durable terminal and must not drop the cue.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(svc.store.list_undelivered_job_notifications(Some(&sid)).unwrap().len(), 1);
    append_observed_event(
        &svc.dispatcher,
        &sid,
        "run.finished",
        Some(run),
        json!({"status":"succeeded","reason":"hot_deploy_continued"}),
        None,
        auth::now_ms(),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.started").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue was never retried after its terminal became durable");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !svc.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue stayed undelivered");
}

/// A deploy.continue cue whose source run ended as batch_boundary (hot deploy lost the race with a
/// busy actor) must still open a turn rather than be marked delivered without one.
#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_deploy_continue_opens_turn_after_batch_boundary_terminal() {
    let f = Fixture::new();
    let model_id = harness_providers::chatgpt::persistent::MODEL;
    let svc = &f.service;
    svc.registry.register(ProviderEntry {
        id: "chatgpt".into(),
        kind: "chatgpt".into(),
        base_url: String::new(),
        models: vec![model_id.into()],
        has_key: true,
        provider: Some(f.model.clone()),
    });
    svc.registry.chatgpt.set_test_account("persistent-owner");
    let workspace = f._dir.path().join("batch-boundary-workspace");
    std::fs::create_dir(&workspace).unwrap();
    let sid = svc
        .session_create(
            &f.admin,
            command(
                "batch-boundary-create",
                json!({
                    "workspace_path":workspace, "policy_id":"auto_approve", "thinking":"persistent",
                    "explicit_model":format!("chatgpt/{model_id}"),
                    "features_override":{"tool_surface_mode":"classic_tools","enable_prefetch":false,
                        "enable_rationale":false,"enable_turn_quota":false}
                }),
            ),
        )
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.model.scripts.lock().unwrap().push_back(vec![ModelEvent::TextDelta { text: "continued".into() }]);
    let run = "run_batch_boundary";
    let notification = format!("deploy.continue:{run}");
    let payload = json!({"job_id":notification,"job_kind":"deploy.continue","status":"ready",
        "summary":"[deploy] continue","source_run":run,"account":svc.registry.chatgpt.current_account_key()});
    svc.store
        .enqueue_job_notification(&notification, &sid, "deploy.continue", &payload.to_string(), auth::now_ms())
        .unwrap();
    let runner = svc.sessions.lock().unwrap().get(&sid).unwrap().session_tool_runner.clone();
    runner.jobs.wake_notifications();
    // The first worker round sees no durable terminal and must not drop the cue.
    tokio::time::sleep(Duration::from_millis(100)).await;
    append_observed_event(
        &svc.dispatcher,
        &sid,
        "run.finished",
        Some(run),
        json!({"status":"succeeded","reason":"batch_boundary"}),
        None,
        auth::now_ms(),
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.events(&sid, "run.started").is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue marked delivered without opening a turn");
    tokio::time::timeout(Duration::from_secs(30), async {
        while !svc.store.list_undelivered_job_notifications(Some(&sid)).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("deploy.continue stayed undelivered");
}

#[test]
fn resume_cue_retry_backs_off_one_two_four_capped_at_thirty_seconds() {
    let secs: Vec<u64> = (0..8).map(|n| job_notifications::backoff(n, 1_000, 30_000).as_secs()).collect();
    assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30, 30]);
}

/// No keeper socket or real model: run the same fence/bind/GO calls as the keeper.
#[harness_fixture_test::test]
async fn hot_handoff_preserves_only_session_always_approval() {
    let f = Fixture::new();
    let old = &f.service;
    let sid = f.create();
    let other = old
        .session_create(&f.admin, command("always-other-session", json!({"workspace_id":"isolated"})))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(sid, other);
    old.registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let (permission, accepted, _) =
        old.permissions.request_permission(&sid, "original", "bash", json!(["echo HOT_ALWAYS_OK"])).unwrap();
    old.permission_reply(
        &f.admin,
        command(
            "grant-always",
            json!({
                "permission_id": permission, "decision": "always"
            }),
        ),
    )
    .unwrap();
    assert_eq!(accepted.await.unwrap(), PermissionDecisionKind::Always);

    let manifest = old.hot_fence_manifest(77, &crate::HotWriteGate::default()).await.unwrap();
    let mut legacy: Value = serde_json::from_slice(&manifest).unwrap();
    legacy.as_object_mut().unwrap().remove("always_rules").unwrap();
    RuntimeService::hot_validate_manifest(&serde_json::to_vec(&legacy).unwrap()).unwrap();
    old.hot_commit_detach(77, &manifest).await.unwrap();

    let dispatcher = Dispatcher::new(old.store.clone()).unwrap();
    let registry = Arc::new(ProviderRegistry::new(dispatcher.clone()));
    registry.set_claude_bridge(Arc::new(ClaudeBridge::new(Default::default())));
    let next = Arc::new(RuntimeService::assemble_pre_resume(
        old.store.clone(),
        dispatcher,
        registry,
        old.default_bindings.lock().unwrap().clone(),
    ));
    f.restarts.lock().unwrap().push(next.clone());
    next.hot_bind_manifest(&manifest).await.unwrap();
    next.hot_attach_after_go(&manifest).await.unwrap();

    let runner = |service: &RuntimeService, session: &str, policy: &str| {
        SessionToolRunner::new(
            session.into(),
            "isolated".into(),
            service.resolve_workspace_path("isolated").unwrap(),
            service.store.clone(),
            Arc::new(Mutex::new(HarnessFeatures::vanilla_classic())),
            Arc::new(Mutex::new(policy.into())),
            service.dispatcher.clone(),
            service.permissions.clone(),
        )
    };
    let bash = json!({"cmd":"echo HOT_ALWAYS_OK","rationale":"Run the approved local fixture command."});
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        runner(&next, &sid, "default").execute(
            CallId::new("after-hot"),
            "bash".into(),
            bash.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("hot adopter asked again instead of running the approved command");
    assert!(!result.is_error && result.output.contains("HOT_ALWAYS_OK"), "{}", result.output);
    assert_eq!(f.events(&sid, "permission.requested").len(), 1);

    let result = runner(&next, &other, "deny_unapproved")
        .execute(CallId::new("other-session"), "bash".into(), bash.clone(), CancellationToken::new())
        .await;
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);
    let result = runner(&next, &sid, "deny_unapproved")
        .execute(
            CallId::new("other-action"),
            "write".into(),
            json!({"path":"blocked.txt","content":"no","rationale":"Exercise the action scope of approval."}),
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);

    // A cold restart keeps the rule now: it is persisted, but still scoped to its session and action.
    let cold = f.restart();
    let result = runner(&cold, &sid, "deny_unapproved")
        .execute(CallId::new("after-cold"), "bash".into(), bash.clone(), CancellationToken::new())
        .await;
    assert!(!result.is_error && result.output.contains("HOT_ALWAYS_OK"), "{}", result.output);
    let result = runner(&cold, &other, "deny_unapproved")
        .execute(CallId::new("after-cold-other"), "bash".into(), bash, CancellationToken::new())
        .await;
    assert!(result.is_error && result.output.contains("PERMISSION_DENIED"), "{}", result.output);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn machine_agy_gateway_propagates_to_existing_sessions_and_step_one_boundary() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    install_agy(&f.service.registry, Arc::clone(&mock));
    let sid = create_agy_session(&f).await;

    // Default: machine and session agy_gateway are both false.
    assert!(!f.service.registry.session_agy_gateway_enabled(&sid));
    let handle = f.service.ensure_session(&sid).unwrap();
    let img_blocks =
        vec![Block::Image { blob: harness_types::BlobRef::from_bytes(b"png", "image/png"), alt_text: None }];
    assert_eq!(
        crate::attachments::validate_model(&f.service, &handle, &sid, None, None, &img_blocks).await.unwrap(),
        "skipped"
    );

    // Enable agy_gateway globally at machine scope: existing session immediately inherits it.
    f.service
        .features_set(
            &f.admin,
            command("enable-machine-agy-gw", json!({"scope":"machine","patch":{"agy_gateway":true}})),
        )
        .await
        .unwrap();
    assert!(
        f.service.registry.session_agy_gateway_enabled(&sid),
        "existing session must inherit global machine agy_gateway=true"
    );
    assert_eq!(
        crate::attachments::validate_model(&f.service, &handle, &sid, None, None, &img_blocks).await.unwrap(),
        "sent",
        "images must be sent (not skipped) once global agy_gateway is enabled"
    );

    // Even before step 1 pins run_live_states, input_boundary must already be Api.
    let backend = SessionBackend {
        registry: Arc::clone(&f.service.registry),
        session_id: sid.clone(),
        provider: Mutex::new("agy".to_owned()),
        api_child: None,
        observations: Default::default(),
    };
    assert_eq!(
        backend.input_boundary(&SessionId::new(&sid), &ProviderId::new("agy"), &RunId::new("unpinned-step-1")),
        harness_runtime::InputBoundary::Api
    );

    // Disabling agy_gateway globally clears existing sessions back to native.
    f.service
        .features_set(
            &f.admin,
            command("disable-machine-agy-gw", json!({"scope":"machine","patch":{"agy_gateway":false}})),
        )
        .await
        .unwrap();
    assert!(!f.service.registry.session_agy_gateway_enabled(&sid));
    assert_eq!(
        backend.input_boundary(&SessionId::new(&sid), &ProviderId::new("agy"), &RunId::new("unpinned-step-2")),
        harness_runtime::InputBoundary::NextTurn
    );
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

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_multi_step_cumulative_usage_does_not_overwrite_context_snapshot_or_trigger_false_handoff() {
    let f = Fixture::new();
    let mock = Arc::new(AgyMock::new());
    mock.push(
        vec![
            agy_init_line("conv-run5-repro"),
            json!({
                "event":"step_update",
                "step_update":{
                    "conversation_id":"conv-run5-repro",
                    "step_index":1,
                    "step_type":"agent_response",
                    "state":"DONE",
                    "usage":{"input_tokens":17427,"cache_read_tokens":0,"output_tokens":500}
                }
            })
            .to_string(),
            json!({
                "event":"step_update",
                "step_update":{
                    "conversation_id":"conv-run5-repro",
                    "step_index":3,
                    "step_type":"agent_response",
                    "state":"DONE",
                    "usage":{"input_tokens":9500,"cache_read_tokens":108331,"output_tokens":800}
                }
            })
            .to_string(),
            json!({
                "event":"result",
                "result":{
                    "conversation_id":"conv-run5-repro",
                    "status":"SUCCESS",
                    "response":"done",
                    "usage":{"input_tokens":121915,"cache_read_tokens":994979,"output_tokens":26748}
                }
            })
            .to_string(),
        ],
        Duration::ZERO,
    );
    install_agy(&f.service.registry, Arc::clone(&mock));
    let sid = create_agy_session(&f).await;
    register_mcp(&f.service.registry, &sid);
    f.service
        .turn_send(
            &f.admin,
            command(
                "agy-run5-ctx",
                json!({"session_id":sid,"skip_prefetch":true,"content":[{"type":"text","text":"go"}]}),
            ),
        )
        .await
        .unwrap();
    f.finalized(&sid).await;

    let ctx_events = f.events(&sid, "context.usage");
    assert!(
        ctx_events.iter().all(|e| e["context_tokens"].as_u64() != Some(1_116_894)),
        "cumulative turn usage must never overwrite context.usage: {ctx_events:?}"
    );
    assert!(
        ctx_events.iter().any(|e| e["context_tokens"].as_u64() == Some(117_831)),
        "final per-step ContextSnapshot (117,831) must be recorded: {ctx_events:?}"
    );
    assert!(
        f.events(&sid, "context.activated").is_empty(),
        "46% real context (117.8k / 256k) must not trigger a false forced skeletal_handoff"
    );
    let usage = f.service.usage_get(json!({"session_id":sid})).unwrap();
    assert_eq!(usage["context_usage"]["context_tokens"], 117_831);
}

#[harness_fixture_test::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_gateway_context_new_opens_a_window_like_other_native_apis() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gw_addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&captured);
    let server = tokio::spawn(async move {
        let call = |id: &str, name: &str, args: Value| json!({"functionCall":{"id":id,"name":name,"args":args},"thoughtSignature":"sig"});
        let turns = [
            vec![
                call(
                    "l1",
                    "ledger_append",
                    json!({"task_id":"t","title":"Task","status":"in_progress","text":"Did part one","next_step":"Do part two"}),
                ),
                call("c1", "context", json!({"action":"new"})),
            ],
            vec![json!({"text":"gateway-done"})],
        ];
        for parts in turns {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let body = loop {
                let n = sock.read(&mut tmp).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    if let Ok(body) = serde_json::from_slice::<Value>(&buf[pos + 4..]) {
                        break body;
                    }
                }
            };
            seen.lock().unwrap().push(body);
            let sse = format!(
                "data: {}\n\n",
                json!({"candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":"STOP"}],
    "usageMetadata":{"promptTokenCount":500,"candidatesTokenCount":20}})
            );
            let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}", sse.len());
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    let f = Fixture::new();
    let bridge = Arc::new(AgyBridge::with_runner(
        AgyBridgeConfig { agents_dir: None, auto_register_mcp: false, settings_path: None, ..Default::default() },
        Arc::new(AgyMock::new()),
    ));
    f.service.registry.set_agy_bridge(bridge.clone());
    f.service.registry.set_agy_gateway_url(format!("http://{gw_addr}"));
    f.service.registry.register(ProviderEntry {
        id: "agy".into(),
        kind: "agy".into(),
        base_url: "cli://fixture".into(),
        models: vec!["gemini-4-hydrogen-low".into()],
        has_key: true,
        provider: None,
    });
    let sid = f.create();
    f.service
        .session_update(
            &f.admin,
            command(
                "gw-model",
                json!({"session_id": sid, "expected_seq": f.seq(&sid),
  "patch": {"explicit_model": "agy/gemini-4-hydrogen-low", "thinking": "low"}}),
            ),
        )
        .await
        .unwrap();
    f.service
        .features_set(
            &f.admin,
            command("gw-on", json!({"scope": "session", "id": sid, "patch": {"agy_gateway": true}})),
        )
        .await
        .unwrap();
    f.service
        .turn_send(
            &f.admin,
            command(
                "gw-window",
                json!({"session_id": sid, "skip_prefetch": true,
  "content": [{"type": "text", "text": "GATEWAY_WINDOW_TASK"}]}),
            ),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while f.events(&sid, "run.finished").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(f.events(&sid, "run.finished")[0]["status"], "succeeded", "{:?}", f.events(&sid, "run.finished"));
    assert_eq!(f.events(&sid, "context.activated").iter().filter(|e| e["reason"] == "skeletal_handoff").count(), 1);
    {
        let requests = captured.lock().unwrap();
        let first = requests[0].to_string();
        assert!(first.contains("request a fresh one"), "{first}");
        let second = requests[1].to_string();
        assert!(second.contains("[Harness context handoff: continue the current task]"), "{second}");
    }
    server.await.unwrap();
    bridge.shutdown(Duration::from_secs(1)).await;
}
