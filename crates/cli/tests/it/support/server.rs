//! A server in this process, with a fake model behind every tier or with real providers.

use std::collections::HashMap;
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use harness_cli::config::AppConfig;
use harness_providers::{ClaudeBridge, RequestProvider};
use harness_server::{
    auth::{load_or_create_key, now_ms, Allowlist},
    runtime_bridge::{ProviderEntry, ProviderRegistry, RuntimeService},
    Server,
};
use harness_store::{Store, StoreConfig};
use harness_types::{
    ids::ProviderId,
    tiers::{ThinkingLevel, Tier, TierBindingInfo, TierBindingTarget},
};
use serde_json::json;
use tokio::sync::oneshot;

use super::{command, connect_ws, free_port, hello, http_raw, local, pair_web, rpc_result, Chat, FakeModel, WsConn};

pub struct TestServer {
    pub port: u16,
    pub master_token: String,
    pub model: Arc<FakeModel>,
    pub store: Store,
    pub providers: Arc<ProviderRegistry>,
    /// The cookies of the devices by name.
    devices: Mutex<HashMap<String, String>>,
    runtime: Option<Arc<RuntimeService>>,
    shutdown: Option<oneshot::Sender<()>>,
    done: Option<oneshot::Receiver<()>>,
    dir: Option<tempfile::TempDir>,
}

impl TestServer {
    pub async fn start(web_dist: Option<PathBuf>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Self::start_at(dir.path(), web_dist).await;
        server.dir = Some(dir);
        server
    }

    pub async fn start_at(root: &Path, web_dist: Option<PathBuf>) -> Self {
        Self::start_with_bridge(root, web_dist, None).await
    }

    /// With a bridge the tiers use it instead of the fake model.
    pub async fn start_with_bridge(root: &Path, web_dist: Option<PathBuf>, bridge: Option<Arc<ClaudeBridge>>) -> Self {
        let model = Arc::new(FakeModel::default());
        let tiers = [
            (Tier::Low, "model-low", ThinkingLevel::Off),
            (Tier::Med, "model-a", ThinkingLevel::Medium),
            (Tier::High, "model-b", ThinkingLevel::High),
            (Tier::XHigh, "model-xhigh", ThinkingLevel::XHigh),
        ];
        let entry = ProviderEntry {
            id: "fake".to_owned(),
            kind: if bridge.is_some() { "claude-bridge" } else { "anthropic" }.to_owned(),
            base_url: "http://127.0.0.1:0".to_owned(),
            models: tiers.iter().map(|(_, model, _)| (*model).to_owned()).collect(),
            has_key: true,
            provider: bridge.is_none().then(|| Arc::clone(&model) as Arc<dyn RequestProvider>),
        };
        let bindings = tiers.map(|(tier, model, thinking)| TierBindingInfo {
            tier,
            primary: TierBindingTarget {
                provider_id: ProviderId::new("fake"),
                model_id: model.to_owned(),
                default_thinking: thinking,
            },
            fallback: None,
        });
        Self::launch(root, web_dist, model, |server| {
            let registry = ProviderRegistry::new(server.dispatcher.clone());
            registry.register(entry);
            if let Some(bridge) = bridge {
                registry.set_claude_bridge(bridge);
            }
            (Arc::new(registry), bindings.to_vec())
        })
        .await
    }

    /// With the providers and tiers of a configuration.
    pub async fn start_configured(config: &AppConfig) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let providers = |server: &Server| (config.build_registry(server.dispatcher.clone()), config.to_tier_bindings());
        let mut server = Self::launch(dir.path(), None, Arc::default(), providers).await;
        server.dir = Some(dir);
        server
    }

    async fn launch(
        root: &Path,
        web_dist: Option<PathBuf>,
        model: Arc<FakeModel>,
        providers: impl FnOnce(&Server) -> (Arc<ProviderRegistry>, Vec<TierBindingInfo>),
    ) -> Self {
        let port = free_port();
        let store = Store::open(StoreConfig::new(root.join("data"))).unwrap();
        let hosts = vec![format!("127.0.0.1:{port}")];
        let origins = vec![format!("http://127.0.0.1:{port}")];
        let mut server = Server::new(store.clone(), Allowlist::new(hosts, origins).unwrap()).unwrap();
        let (providers, bindings) = providers(&server);
        let runtime =
            RuntimeService::new(store.clone(), server.dispatcher.clone(), Arc::clone(&providers), bindings).unwrap();
        let runtime = Arc::new(runtime);
        server = server.with_runtime(Arc::clone(&runtime));
        if let Some(dist) = web_dist {
            server = server.with_web_dist(dist);
        }
        let master_token = load_or_create_key(&root.join("auth")).unwrap();
        server.auth.bootstrap(&master_token, now_ms()).unwrap();

        let (shutdown, stop) = oneshot::channel::<()>();
        let (ended, done) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let stop = async move { drop(stop.await) };
            server.serve(port, stop).await.expect("serve");
            let _ = ended.send(());
        });
        let started = Instant::now();
        while TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err() {
            assert!(started.elapsed() < Duration::from_secs(60), "the server does not listen");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Self {
            port,
            master_token,
            model,
            store,
            providers,
            devices: Mutex::default(),
            runtime: Some(runtime),
            shutdown: Some(shutdown),
            done: Some(done),
            dir: None,
        }
    }

    pub fn http_raw(&self, method: &str, path: &str, origin: Option<&str>, body: Option<&str>) -> String {
        http_raw(local(self.port), method, path, origin, body)
    }

    pub fn pair_web(&self, label: &str) -> String {
        pair_web(local(self.port), &self.master_token, label)
    }

    pub async fn connect_ws(&self, cookie: &str) -> WsConn {
        connect_ws(local(self.port), cookie).await
    }

    /// A connection of the device with this name, which is paired the first time.
    pub async fn connect(&self, device: &str) -> WsConn {
        let cookie = self.devices.lock().unwrap().get(device).cloned();
        let cookie = cookie.unwrap_or_else(|| self.pair_web(device));
        self.devices.lock().unwrap().insert(device.to_owned(), cookie.clone());
        let mut ws = self.connect_ws(&cookie).await;
        hello(&mut ws, device).await;
        ws
    }

    /// The device with this name in a new session on the middle tier. The preset is the one of the whole server.
    pub async fn chat(&self, name: &str, preset: &str) -> Chat {
        let mut ws = self.connect(name).await;
        let features = json!({"scope": "machine", "preset": preset, "command": command()});
        rpc_result(&mut ws, "preset", "features.set", features).await;
        Chat::create(ws, name, "med").await
    }

    /// The directory in which the tools of a session work.
    pub fn workspace(&self, chat: &Chat) -> PathBuf {
        let sql = "SELECT w.path_display FROM session s JOIN workspace w ON w.id = s.workspace_id WHERE s.id=?1";
        let path = self.store.read_with(|c| Ok(c.query_row(sql, [&chat.session_id], |row| row.get::<_, String>(0))?));
        PathBuf::from(path.unwrap())
    }
}

/// The server has ended and let go of its files before the directory is removed.
impl Drop for TestServer {
    fn drop(&mut self) {
        drop(self.shutdown.take());
        let (done, runtime) = (self.done.take(), self.runtime.take());
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                if let Some(done) = done {
                    let _ = tokio::time::timeout(Duration::from_secs(10), done).await;
                }
                if let Some(runtime) = &runtime {
                    runtime.shutdown().await;
                }
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
        });
        drop(runtime);
        if let Some(dir) = self.dir.take() {
            let _ = dir.close();
        }
    }
}
