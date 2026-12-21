//! Opt-in keeper entry points: managed brain handoff, process ownership and preflight.

use crate::{hot_bridge::BridgeBroker, hot_http::HttpBroker, hot_ipc, hot_process::ProcessBroker, hot_switch::StatusBook};
use harness_cli::config::AppConfig;
use harness_providers::{ClaudeBridgeRunner, SpawnedClaudeBridge};
use harness_types::ProviderError;
use serde_json::{json, Value};
use std::{
    error::Error,
    io::{self, Cursor, Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};

const HELP: &str = "harness keeper run <local-ipc> [--brain <staged-release> -- <serve flags>]\nharness keeper status <local-ipc> [deploy-id]\nharness keeper preflight <release-dir> <data-dir> <config-file>\nManaged keeper-only serve flag: --deploy-state <file>";

pub(crate) async fn entry(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    if args.len() >= 5 && args[0] == "run" && args[2] == "--brain" && args[4] == "--" {
        let endpoint = &args[1];
        let launch = crate::hot_managed::Launch::new(endpoint, &args[5..])?;
        let release = std::fs::canonicalize(&args[3])?;
        let listener = hot_ipc::bind(endpoint)?;
        let broker = BridgeBroker::default();
        let _owner = broker.own_managed()?;
        let book = Arc::new(StatusBook::default());
        let manager = Arc::new(std::sync::OnceLock::new());
        let processes = ProcessBroker::default();
        let http = HttpBroker::new();
        let startup = crate::hot_managed::Manager::start_with_http(
            launch,
            &release,
            book.clone(),
            broker.clone(),
            processes.clone(),
            http.clone(),
        );
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        // The initial brain already needs the broker for its Claude startup probe.
        let relay = tokio::spawn(serve_with(
            listener,
            broker.clone(),
            processes,
            http,
            book,
            manager.clone(),
            async {
                let _ = ended.await;
            },
        ));
        let result = match startup.await {
            Ok(active) => {
                active.supervise();
                let _ = manager.set(active);
                tokio::signal::ctrl_c().await
            }
            Err(reason) => Err(io::Error::other(reason)),
        };
        let _ = end.send(());
        relay.await??;
        return Ok(result?);
    }
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["run", endpoint] => {
            let listener = hot_ipc::bind(endpoint)?;
            serve(
                listener,
                BridgeBroker::default(),
                Arc::new(StatusBook::default()),
                async {
                    let _ = tokio::signal::ctrl_c().await;
                },
            )
            .await?;
        }
        ["status", endpoint] => {
            let health = request(endpoint, &json!({"op":"keeper_status"})).await?;
            println!("{health}");
        }
        ["status", endpoint, id] => {
            let deployment = request(
                endpoint,
                &json!({"op":"keeper_status","deploy_id":id.parse::<u64>()?}),
            )
            .await?;
            println!("{deployment}");
        }
        ["preflight", release, data, config] => {
            preflight(Path::new(release), Path::new(data), Path::new(config))?;
            println!("{}", json!({"ready":true,"read_only":true}));
        }
        ["protocol"] => println!("{}", harness_server::runtime_bridge::HOT_HANDOFF_VERSION),
        ["--help"] | [] => println!("{HELP}"),
        _ => return Err(HELP.into()),
    }
    Ok(())
}

pub(crate) fn preflight(release: &Path, data: &Path, config: &Path) -> Result<(), Box<dyn Error>> {
    let meta: Value = serde_json::from_slice(&std::fs::read(release.join("deploy-release.json"))?)?;
    if !meta["commit"]
        .as_str()
        .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err("invalid staged release commit".into());
    }
    for file in [
        if cfg!(windows) {
            "harness.exe"
        } else {
            "harness"
        },
        "web/dist/index.html",
        "bridge/claude/main.mjs",
    ] {
        if !release.join(file).is_file() {
            return Err(format!("staged release missing {file}").into());
        }
    }
    let raw: Value = serde_json::from_slice(&std::fs::read(config)?)?;
    if raw["schema_version"] != AppConfig::CURRENT_SCHEMA_VERSION {
        return Err("config requires cold startup before hot deployment".into());
    }
    AppConfig::parse_current_config(raw)?;
    harness_store::migrate::check_hot_schema(&data.join("database.sqlite"))?;
    Ok(())
}

pub(crate) async fn serve(
    listener: hot_ipc::Listener,
    broker: BridgeBroker,
    statuses: Arc<StatusBook>,
    shutdown: impl std::future::Future<Output = ()>,
) -> io::Result<()> {
    serve_with(
        listener,
        broker,
        ProcessBroker::default(),
        HttpBroker::new(),
        statuses,
        Arc::default(),
        shutdown,
    )
    .await
}

type Managed = Arc<std::sync::OnceLock<Arc<crate::hot_managed::Manager>>>;
async fn serve_with(
    mut listener: hot_ipc::Listener,
    broker: BridgeBroker,
    processes: ProcessBroker,
    http: HttpBroker,
    statuses: Arc<StatusBook>,
    managed: Managed,
    shutdown: impl std::future::Future<Output = ()>,
) -> io::Result<()> {
    tokio::pin!(shutdown);
    let mut links = tokio::task::JoinSet::new();
    let result = loop {
        let link = tokio::select! {
            _ = &mut shutdown => break Ok(()),
            _ = links.join_next(), if !links.is_empty() => continue,
            link = listener.accept() => match link {
                Ok(link) => link,
                Err(error) => break Err(error),
            },
        };
        let broker = broker.clone();
        let statuses = Arc::clone(&statuses);
        let processes = processes.clone();
        let http = http.clone();
        let manager = managed.clone();
        links.spawn(async move {
            // Never print untrusted commands: the spawn request includes bridge env.
            let _ = dispatch(link, broker, statuses, processes, http, manager).await;
        });
    };
    links.shutdown().await;
    http.stop_all().await;
    broker.stop_all().await;
    result
}

async fn dispatch(
    link: hot_ipc::Stream,
    broker: BridgeBroker,
    statuses: Arc<StatusBook>,
    processes: ProcessBroker,
    http: HttpBroker,
    managed: Managed,
) -> io::Result<()> {
    let mut link = tokio::io::BufReader::new(link);
    let mut line = String::new();
    if link.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let msg: Value = serde_json::from_str(&line)?;
    if msg["op"] == "brain_register_cold" {
        return broker.cold_owner(link).await;
    }
    if msg["op"] == "keeper_deploy" {
        let result = match (managed.get(), msg["release"].as_str()) {
            (Some(manager), Some(release)) => {
                manager
                    .queue(
                        Path::new(release),
                        msg["session"].as_str().map(str::to_owned),
                    )
                    .await
            }
            _ => Err("a managed --brain keeper and staged release are required".into()),
        }
        .unwrap_or_else(|error| json!({"ok":false,"error":error}));
        return link
            .get_mut()
            .write_all(format!("{result}\n").as_bytes())
            .await;
    }
    if msg["op"] == "keeper_status" {
        let status = match msg["deploy_id"].as_u64() {
            Some(id) => match statuses.status(id) {
                Some(status) => json!({"ok":true,"keeper_pid":std::process::id(),"deploy_id":id,"status":status}),
                None => json!({"ok":false,"error":"unknown deploy id"}),
            },
            None => managed.get().map(|m| m.status()).unwrap_or_else(||
                json!({"ok":true,"keeper_pid":std::process::id(),"live_deploy_enabled":false,
                    "deployment_in_progress":false,"brain_pid":null,"brain_commit":null,"brain_release":null})),
        };
        return link
            .get_mut()
            .write_all(format!("{status}\n").as_bytes())
            .await;
    }
    if msg["op"].as_str().is_some_and(|op| op.starts_with("process_")) {
        let command = serde_json::from_value(msg)?;
        let result = tokio::task::spawn_blocking(move || processes.run(command)).await.map_err(io::Error::other)?;
        let response = result.unwrap_or_else(|error| json!({"ok":false,"error":error.to_string()}));
        return link.get_mut().write_all(format!("{response}\n").as_bytes()).await;
    }
    if msg["op"]
        .as_str()
        .is_some_and(|op| op.starts_with("http_") || op == "agy_gateway_ensure")
    {
        return http.serve(msg, link).await;
    }
    broker.serve(serde_json::from_value(msg)?, link).await
}

pub(crate) async fn queue_deploy(
    endpoint: &str,
    release: &Path,
    session: Option<&str>,
) -> io::Result<Value> {
    let release = std::fs::canonicalize(release)?;
    request(
        endpoint,
        &json!({"op":"keeper_deploy","release":release,"session":session}),
    )
    .await
}

pub(crate) async fn request(endpoint: &str, msg: &Value) -> io::Result<Value> {
    tokio::time::timeout(std::time::Duration::from_secs(20), request_inner(endpoint, msg))
        .await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "keeper response deadline"))?
}

pub(crate) async fn request_inner(endpoint: &str, msg: &Value) -> io::Result<Value> {
    let mut link = BufReader::new(hot_ipc::connect(endpoint).await?);
    link.get_mut()
        .write_all(format!("{msg}\n").as_bytes())
        .await?;
    let mut line = String::new();
    link.read_line(&mut line).await?;
    checked_response(&line)
}

fn checked_response(line: &str) -> io::Result<Value> {
    let result: Value = serde_json::from_str(line)?;
    if result["ok"] == true {
        Ok(result)
    } else {
        Err(io::Error::other(
            result["error"]
                .as_str()
                .unwrap_or("keeper rejected request"),
        ))
    }
}

/// Production Claude spawn can opt into keeper ownership without enabling live adoption.
pub(crate) struct KeeperClaudeRunner {
    endpoint: String,
    seq: AtomicU64,
}

impl KeeperClaudeRunner {
    pub(crate) fn new(endpoint: String) -> Self {
        Self {
            endpoint,
            seq: AtomicU64::new(1),
        }
    }
}

async fn open_link(endpoint: &str, command: &Value) -> io::Result<BufReader<hot_ipc::Stream>> {
    tokio::time::timeout(std::time::Duration::from_secs(20), open_link_inner(endpoint, command))
        .await.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "keeper response deadline"))?
}

async fn open_link_inner(endpoint: &str, command: &Value) -> io::Result<BufReader<hot_ipc::Stream>> {
    let mut link = BufReader::new(hot_ipc::connect(endpoint).await?);
    link.get_mut()
        .write_all(format!("{command}\n").as_bytes())
        .await?;
    let mut line = String::new();
    link.read_line(&mut line).await?;
    checked_response(&line)?;
    Ok(link)
}

pub(crate) async fn register_cold_brain(endpoint: &str) -> io::Result<BufReader<hot_ipc::Stream>> {
    open_link(endpoint, &json!({"op":"brain_register_cold"})).await
}

struct BridgeInput(mpsc::UnboundedSender<Vec<u8>>);

impl Write for BridgeInput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .send(buf.to_vec())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct BridgeOutput(mpsc::Receiver<io::Result<Vec<u8>>>, Cursor<Vec<u8>>);

impl Read for BridgeOutput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.1.position() as usize == self.1.get_ref().len() {
            let Some(chunk) = self.0.blocking_recv() else {
                return Ok(0);
            };
            self.1 = Cursor::new(chunk?);
        }
        Read::read(&mut self.1, buf)
    }
}

fn ipc_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
}

impl ClaudeBridgeRunner for KeeperClaudeRunner {
    fn supports_hot_attach(&self) -> bool {
        true
    }
    fn spawn(
        &self,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        let id = format!(
            "{}-{}",
            std::process::id(),
            self.seq.fetch_add(1, Ordering::Relaxed)
        );
        self.spawn_with_id(id, node, script, cwd, env_vars)
    }

    fn spawn_session(
        &self,
        session: &str,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.spawn_with_id(format!("session:{session}"), node, script, cwd, env_vars)
    }

    fn attach_session(&self, session: &str) -> Result<SpawnedClaudeBridge, ProviderError> {
        self.connect_bridge(format!("session:{session}"), None)
    }
}

impl KeeperClaudeRunner {
    fn spawn_with_id(
        &self,
        bridge_id: String,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        let spawn = json!({"op":"bridge_spawn","bridge_id":bridge_id,"node_bin":node,
            "script_path":script,"cwd":cwd,"env_vars":env_vars});
        self.connect_bridge(bridge_id, Some(spawn))
    }

    fn connect_bridge(
        &self,
        bridge_id: String,
        spawn: Option<Value>,
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        let transport = |e: io::Error| ProviderError::Transport {
            message: format!("Claude keeper: {e}"),
            retryable: false,
        };
        let endpoint = self.endpoint.clone();
        let attach = json!({"op":"bridge_attach","bridge_id":bridge_id});
        let stop = json!({"op":"bridge_stop","bridge_id":bridge_id});
        let stop_endpoint = endpoint.clone();
        let stop_command = stop.clone();
        let (started, wait) = std::sync::mpsc::sync_channel(1);
        let (input, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (output_tx, output) = mpsc::channel(8);
        // A single async duplex connection; a synchronous Windows pipe read can
        // otherwise hold up the writer. This also keeps startup off Tokio workers.
        std::thread::Builder::new()
            .name("keeper-claude-stdio".into())
            .spawn(move || {
                let rt = match ipc_runtime() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = started.send(Err(e));
                        return;
                    }
                };
                rt.block_on(async {
                    let just_spawned = spawn.is_some();
                    if let Some(spawn) = spawn {
                        if let Err(e) = open_link(&endpoint, &spawn).await {
                            let _ = started.send(Err(e));
                            return;
                        }
                    }
                    let link = match open_link(&endpoint, &attach).await {
                        Ok(link) => link,
                        Err(e) => {
                            if just_spawned {
                                let _ = open_link(&endpoint, &stop).await;
                            }
                            let _ = started.send(Err(e));
                            return;
                        }
                    };
                    if started.send(Ok(())).is_err() {
                        drop(link);
                        if just_spawned {
                            let _ = open_link(&endpoint, &stop).await;
                        }
                        return;
                    }
                    let (mut reader, mut writer) = tokio::io::split(link);
                    let write = async {
                        while let Some(bytes) = input_rx.recv().await {
                            writer.write_all(&bytes).await?;
                        }
                        io::Result::Ok(())
                    };
                    let read = async {
                        let mut buf = [0; 8192];
                        loop {
                            let n = reader.read(&mut buf).await?;
                            if n == 0 || output_tx.send(Ok(buf[..n].to_vec())).await.is_err() {
                                return io::Result::Ok(());
                            }
                        }
                    };
                    if let Err(e) =
                        tokio::select! { result = write => result, result = read => result }
                    {
                        let _ = output_tx.try_send(Err(e));
                    }
                });
            })
            .map_err(transport)?;
        wait.recv_timeout(std::time::Duration::from_secs(45))
            .map_err(|e| transport(io::Error::other(e)))?
            .map_err(transport)?;
        Ok(SpawnedClaudeBridge {
            stdin: Box::new(BridgeInput(input)),
            stdout: Box::new(BridgeOutput(output, Cursor::new(Vec::new()))),
            kill: Arc::new(move || {
                let endpoint = stop_endpoint.clone();
                let stop = stop_command.clone();
                let _ = std::thread::spawn(move || {
                    if let Ok(rt) = ipc_runtime() {
                        let _ = rt.block_on(open_link(&endpoint, &stop));
                    }
                })
                .join();
            }),
        })
    }
}

// Exercise the actual Windows pipe; Unix-domain sockets are not needed by the
// broker's portable fake-process tests.
#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{future::Future, io::BufRead, time::Duration};
    use tokio::time::Instant;

    async fn duplex_phase<T, E: std::fmt::Debug>(
        deadline: Instant,
        name: &str,
        operation: impl Future<Output = Result<T, E>>,
    ) -> T {
        let started = Instant::now();
        let result = tokio::time::timeout_at(deadline, operation).await;
        let elapsed = started.elapsed();
        eprintln!("keeper duplex {name}: {elapsed:?}");
        match result {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => panic!("keeper duplex {name} failed after {elapsed:?}: {error:?}"),
            Err(_) => panic!("keeper duplex {name} timed out after {elapsed:?} (10s total budget)"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_keeper_runner_duplex_and_status_without_brain() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = format!(r"\\.\pipe\minar-keeper-runner-{}", std::process::id());
        let listener = hot_ipc::bind(&endpoint).unwrap();
        let book = Arc::new(StatusBook::default());
        let deploy_id = book.queue();
        book.finish(
            deploy_id,
            crate::hot_switch::DeployStatus::RecoveryFailed {
                reason: "synthetic".into(),
            },
        );
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(listener, BridgeBroker::default(), book, async {
            let _ = stopped.await;
        }));
        let status = request(
            &endpoint,
            &json!({"op":"keeper_status","deploy_id":deploy_id}),
        )
        .await
        .unwrap();
        assert_eq!(status["status"]["status"], "recovery_failed");

        let path = dir.path().join("fixture.cjs");
        std::fs::write(&path, b"require('node:readline').createInterface({input:process.stdin}).on('line',s=>console.log(s));").unwrap();
        let checkout = dir.path().to_owned();
        let deadline = Instant::now() + Duration::from_secs(10);
        let bridge_id = "duplex-fixture";
        let runner = KeeperClaudeRunner::new(endpoint.clone());
        let SpawnedClaudeBridge {
            mut stdin, stdout, ..
        } = duplex_phase(deadline, "spawn/attach", async move {
            tokio::task::spawn_blocking(move || {
                runner.spawn_with_id(bridge_id.into(), Path::new("node"), &path, &checkout, &[])
            })
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
        })
        .await;
        let (line, _stdin) = duplex_phase(deadline, "echo", async move {
            tokio::task::spawn_blocking(move || -> io::Result<_> {
                let (reading, ready) = std::sync::mpsc::sync_channel(0);
                let read = std::thread::spawn(move || -> io::Result<String> {
                    let mut stdout = std::io::BufReader::new(stdout);
                    let mut line = String::new();
                    let _ = reading.send(());
                    stdout.read_line(&mut line)?;
                    Ok(line)
                });
                ready
                    .recv()
                    .map_err(|_| io::Error::other("echo reader exited before starting"))?;
                writeln!(stdin, "duplex")?;
                let line = read.join().expect("echo reader panicked")?;
                Ok((line, stdin))
            })
            .await
            .map_err(io::Error::other)?
        })
        .await;
        assert_eq!(line, "duplex\n", "keeper duplex echo mismatch");

        // The production kill closure sends this same IPC request but discards the
        // reply; check the actual keeper acknowledgement to isolate cleanup failures.
        duplex_phase(
            deadline,
            "stop ACK",
            request(&endpoint, &json!({"op":"bridge_stop","bridge_id":bridge_id})),
        )
        .await;
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}
