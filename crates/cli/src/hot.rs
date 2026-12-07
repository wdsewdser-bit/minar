//! Opt-in keeper entry points. P1a exposes transport and preflight, not live deploy.

use crate::{hot_bridge::BridgeBroker, hot_ipc, hot_process::ProcessBroker, hot_switch::StatusBook};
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

const HELP: &str = "harness keeper run <local-ipc>\nharness keeper status <local-ipc> [deploy-id]\nharness keeper preflight <release-dir> <data-dir> <config-file>";

pub(crate) async fn entry(args: Vec<String>) -> Result<(), Box<dyn Error>> {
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
        ["--help"] | [] => println!("{HELP}"),
        _ => return Err(HELP.into()),
    }
    Ok(())
}

fn preflight(release: &Path, data: &Path, config: &Path) -> Result<(), Box<dyn Error>> {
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
    mut listener: hot_ipc::Listener,
    broker: BridgeBroker,
    statuses: Arc<StatusBook>,
    shutdown: impl std::future::Future<Output = ()>,
) -> io::Result<()> {
    tokio::pin!(shutdown);
    let mut links = tokio::task::JoinSet::new();
    let processes = ProcessBroker::default();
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
        links.spawn(async move {
            // Never print untrusted commands: the spawn request includes bridge env.
            let _ = dispatch(link, broker, statuses, processes).await;
        });
    };
    links.shutdown().await;
    broker.stop_all().await;
    result
}

async fn dispatch(
    link: hot_ipc::Stream,
    broker: BridgeBroker,
    statuses: Arc<StatusBook>,
    processes: ProcessBroker,
) -> io::Result<()> {
    let mut link = tokio::io::BufReader::new(link);
    let mut line = String::new();
    if link.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let msg: Value = serde_json::from_str(&line)?;
    if msg["op"] == "keeper_status" {
        let status = match msg["deploy_id"].as_u64() {
            Some(id) => match statuses.status(id) {
                Some(status) => json!({"ok":true,"deploy_id":id,"status":status}),
                None => json!({"ok":false,"error":"unknown deploy id"}),
            },
            None => json!({"ok":true,"keeper_pid":std::process::id(),"live_deploy_enabled":false}),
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
    broker.serve(serde_json::from_value(msg)?, link).await
}

pub(crate) async fn request(endpoint: &str, msg: &Value) -> io::Result<Value> {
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
    let mut link = BufReader::new(hot_ipc::connect(endpoint).await?);
    link.get_mut()
        .write_all(format!("{command}\n").as_bytes())
        .await?;
    let mut line = String::new();
    link.read_line(&mut line).await?;
    checked_response(&line)?;
    Ok(link)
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
    fn spawn(
        &self,
        node: &Path,
        script: &Path,
        cwd: &Path,
        env_vars: &[(String, String)],
    ) -> Result<SpawnedClaudeBridge, ProviderError> {
        let transport = |e: io::Error| ProviderError::Transport {
            message: format!("Claude keeper: {e}"),
            retryable: false,
        };
        let bridge_id = format!(
            "{}-{}",
            std::process::id(),
            self.seq.fetch_add(1, Ordering::Relaxed)
        );
        let endpoint = self.endpoint.clone();
        let spawn = json!({"op":"bridge_spawn","bridge_id":bridge_id,"node_bin":node,
            "script_path":script,"cwd":cwd,"env_vars":env_vars});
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
                    if let Err(e) = open_link(&endpoint, &spawn).await {
                        let _ = started.send(Err(e));
                        return;
                    }
                    let link = match open_link(&endpoint, &attach).await {
                        Ok(link) => link,
                        Err(e) => {
                            let _ = open_link(&endpoint, &stop).await;
                            let _ = started.send(Err(e));
                            return;
                        }
                    };
                    if started.send(Ok(())).is_err() {
                        drop(link);
                        let _ = open_link(&endpoint, &stop).await;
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
        wait.recv()
            .map_err(|_| transport(io::Error::from(io::ErrorKind::BrokenPipe)))?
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
    use std::{io::BufRead, time::Duration};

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
        let reader = tokio::task::spawn_blocking(move || {
            let runner = KeeperClaudeRunner::new(endpoint);
            let SpawnedClaudeBridge {
                mut stdin,
                stdout,
                kill,
            } = runner
                .spawn(Path::new("node"), &path, &checkout, &[])
                .expect("spawn fixture");
            let read = std::thread::spawn(move || {
                let mut stdout = std::io::BufReader::new(stdout);
                let mut line = String::new();
                stdout.read_line(&mut line).unwrap();
                line
            });
            // Provider stdout is already waiting when stdin writes the first RPC.
            std::thread::sleep(Duration::from_millis(100));
            writeln!(stdin, "duplex").unwrap();
            let line = read.join().unwrap();
            kill();
            assert_eq!(line, "duplex\n");
        });
        tokio::time::timeout(Duration::from_secs(10), reader)
            .await
            .unwrap()
            .unwrap();
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }
}
