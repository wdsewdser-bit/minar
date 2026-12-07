//! Keeper-owned Claude children. The control line is keeper JSON; after an attach
//! response the connection carries only the child's original stdin/stdout bytes.
use harness_providers::claude_bridge::{SpawnedClaudeBridge, SystemClaudeBridgeRunner};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, Mutex as AsyncMutex},
};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum BridgeCommand {
    BridgeSpawn {
        bridge_id: String,
        node_bin: PathBuf,
        script_path: PathBuf,
        cwd: PathBuf,
        env_vars: Vec<(String, String)>,
    },
    BridgeAttach {
        bridge_id: String,
    },
    BridgeStop {
        bridge_id: String,
    },
}

const CHUNK: usize = 8192;
const GAP_OUTPUT_CHUNKS: usize = (16 * 1024 * 1024) / CHUNK;

struct ChildIo {
    stdin: mpsc::Sender<Vec<u8>>,
    stdout: AsyncMutex<Output>,
}

struct Output {
    queue: mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    offset: usize,
}

// Ownership of the kill handle stays in the keeper registry, never the IPC attachment.
struct OwnedChild {
    io: Arc<ChildIo>,
    kill: Arc<dyn Fn() + Send + Sync>,
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        (self.kill)();
    }
}

impl OwnedChild {
    fn new(child: SpawnedClaudeBridge) -> Self {
        let SpawnedClaudeBridge {
            mut stdin,
            mut stdout,
            kill,
        } = child;
        // Bounded in bytes even with no brain attached. Once full, the child's
        // OS stdout pipe supplies backpressure; no line parsing or spill log.
        let (out_tx, out_rx) = mpsc::channel(GAP_OUTPUT_CHUNKS);
        std::thread::spawn(move || {
            let mut buf = [0; CHUNK];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 || out_tx.blocking_send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let (in_tx, mut in_rx) = mpsc::channel::<Vec<u8>>(8);
        std::thread::spawn(move || {
            while let Some(bytes) = in_rx.blocking_recv() {
                if stdin.write_all(&bytes).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        Self {
            kill,
            io: Arc::new(ChildIo {
                stdin: in_tx,
                stdout: AsyncMutex::new(Output {
                    queue: out_rx,
                    pending: Vec::new(),
                    offset: 0,
                }),
            }),
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct BridgeBroker(Arc<Mutex<HashMap<String, OwnedChild>>>);

async fn status(
    link: &mut BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    error: Option<String>,
) -> io::Result<()> {
    let mut bytes = match error {
        None => br#"{"ok":true}"#.to_vec(),
        Some(error) => serde_json::to_vec(&serde_json::json!({"ok":false,"error":error}))?,
    };
    bytes.push(b'\n');
    link.get_mut().write_all(&bytes).await?;
    link.get_mut().flush().await
}

impl BridgeBroker {
    pub(crate) async fn serve(
        &self,
        cmd: BridgeCommand,
        mut link: BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    ) -> io::Result<()> {
        match cmd {
            BridgeCommand::BridgeSpawn {
                bridge_id,
                node_bin,
                script_path,
                cwd,
                env_vars,
            } => {
                let children = self.0.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let mut children = children.lock().unwrap();
                    if children.contains_key(&bridge_id) {
                        return Err("bridge already exists".to_string());
                    }
                    let child = SystemClaudeBridgeRunner::spawn_keeper_owned(
                        &node_bin,
                        &script_path,
                        &cwd,
                        &env_vars,
                    )
                    .map_err(|e| e.to_string())?;
                    children.insert(bridge_id, OwnedChild::new(child));
                    Ok(())
                })
                .await
                .map_err(io::Error::other)?;
                status(&mut link, result.err()).await
            }
            BridgeCommand::BridgeStop { bridge_id } => {
                let removed = self.0.lock().unwrap().remove(&bridge_id);
                if let Some(child) = removed {
                    tokio::task::spawn_blocking(move || drop(child))
                        .await
                        .map_err(io::Error::other)?;
                    status(&mut link, None).await
                } else {
                    status(&mut link, Some("unknown bridge".into())).await
                }
            }
            BridgeCommand::BridgeAttach { bridge_id } => {
                let io = self
                    .0
                    .lock()
                    .unwrap()
                    .get(&bridge_id)
                    .map(|child| child.io.clone());
                let Some(io) = io else {
                    return status(&mut link, Some("unknown bridge".into())).await;
                };
                let Ok(mut output) = io.stdout.try_lock() else {
                    return status(&mut link, Some("bridge already attached".into())).await;
                };
                status(&mut link, None).await?;
                // Split the buffered reader (not its inner stream): the control
                // reader may already have pulled some pipelined bridge stdin.
                let (mut from_brain, mut to_brain) = tokio::io::split(link);
                let incoming = async {
                    let mut buf = [0; CHUNK];
                    loop {
                        let n = from_brain.read(&mut buf).await?;
                        if n == 0 {
                            return Ok(());
                        }
                        io.stdin.send(buf[..n].to_vec()).await.map_err(|_| {
                            io::Error::new(io::ErrorKind::BrokenPipe, "bridge stdin closed")
                        })?;
                    }
                };
                let outgoing = async {
                    loop {
                        if output.offset == output.pending.len() {
                            let Some(next) = output.queue.recv().await else {
                                return Ok(());
                            };
                            output.pending = next;
                            output.offset = 0;
                        }
                        let n = to_brain.write(&output.pending[output.offset..]).await?;
                        if n == 0 {
                            return Err(io::ErrorKind::WriteZero.into());
                        }
                        output.offset += n;
                    }
                };
                // EOF detaches only the brain. Successful pipe writes are not
                // an application-level acknowledgement; P1b's fence is separate.
                tokio::select! {biased; result = incoming => result, result = outgoing => result}
            }
        }
    }

    pub(crate) async fn stop_all(&self) {
        let children = std::mem::take(&mut *self.0.lock().unwrap());
        let _ = tokio::task::spawn_blocking(move || drop(children)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, DuplexStream};

    async fn open(
        broker: &BridgeBroker,
        cmd: BridgeCommand,
    ) -> (
        BufReader<DuplexStream>,
        tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let (server, client) = tokio::io::duplex(16384);
        let broker = broker.clone();
        let handle = tokio::spawn(async move { broker.serve(cmd, BufReader::new(server)).await });
        (BufReader::new(client), handle)
    }

    async fn line(link: &mut BufReader<DuplexStream>) -> String {
        let mut buf = String::new();
        link.read_line(&mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn hot_bridge_detach_keeps_node_pid_and_ordered_gap_output() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("fixture.cjs");
            std::fs::write(
                &script,
                r#"
const fs = require('node:fs');
const rl = require('node:readline').createInterface({input:process.stdin});
console.log('pid:'+process.pid);
rl.on('line',s=>console.log('echo:'+s+':'+process.pid));
const t = setInterval(()=>{
  if (!fs.existsSync('make-output')) return;
  clearInterval(t);
  fs.writeFileSync('issued','yes');
  for(let i=0;i<128;i++) process.stdout.write(i+':'+('x'.repeat(8192))+'\n');
  process.stdout.write('gap-end\n', () => fs.writeFileSync('flushed','yes'));
},5);
"#,
            )
            .unwrap();
            let broker = BridgeBroker::default();
            let attach = || BridgeCommand::BridgeAttach {
                bridge_id: "child".into(),
            };
            let (mut handshake, task) = open(
                &broker,
                BridgeCommand::BridgeSpawn {
                    bridge_id: "child".into(),
                    node_bin: "node".into(),
                    script_path: script,
                    cwd: dir.path().into(),
                    env_vars: vec![],
                },
            )
            .await;
            assert_eq!(line(&mut handshake).await, "{\"ok\":true}\n");
            task.await.unwrap().unwrap();
            let (mut old, ended) = open(&broker, attach()).await;
            assert_eq!(line(&mut old).await, "{\"ok\":true}\n");
            let boot = line(&mut old).await;
            let pid = boot.trim().strip_prefix("pid:").unwrap();
            let (mut competing, refused) = open(&broker, attach()).await;
            assert!(line(&mut competing).await.contains("already attached"));
            refused.await.unwrap().unwrap();
            old.get_mut().write_all(b"old\n").await.unwrap();
            assert_eq!(line(&mut old).await, format!("echo:old:{pid}\n"));
            drop(old);
            // EOF observed by the keeper before allowing the child to emit.
            ended.await.unwrap().unwrap();
            std::fs::write(dir.path().join("make-output"), b"1").unwrap();
            while !dir.path().join("issued").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // Verify the whole MiB was flushed to the keeper *without* a
            // brain attached, including on Windows where Node writes block.
            while !dir.path().join("flushed").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let (mut new, ended) = open(&broker, attach()).await;
            assert_eq!(line(&mut new).await, "{\"ok\":true}\n");
            for i in 0..128 {
                assert_eq!(line(&mut new).await, format!("{i}:{}\n", "x".repeat(8192)));
            }
            assert_eq!(line(&mut new).await, "gap-end\n");
            new.get_mut().write_all(b"new\n").await.unwrap();
            assert_eq!(line(&mut new).await, format!("echo:new:{pid}\n"));
            broker.stop_all().await;
            assert_eq!(line(&mut new).await, "");
            ended.await.unwrap().unwrap();
        })
        .await
        .expect("synthetic bridge did not finish");
    }
}
