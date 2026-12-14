//! Keeper-owned Claude children. The control line is keeper JSON; after an attach
//! response the connection carries only the child's original stdin/stdout bytes.
use harness_providers::claude_bridge::{SpawnedClaudeBridge, SystemClaudeBridgeRunner};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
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
    /// Only the keeper needs this when the brain is no longer serving.
    BridgeGate {
        bridge_id: String,
        deploy_id: u64,
        decision: GateDecision,
        line: Option<String>,
    },
    BridgeStop {
        bridge_id: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GateDecision {
    Release,
    Terminate,
}

const CHUNK: usize = 8192;
const GAP_OUTPUT_CHUNKS: usize = (16 * 1024 * 1024) / CHUNK;

struct ChildIo {
    stdin: mpsc::Sender<Vec<u8>>,
    stdout: AsyncMutex<Output>,
    released: tokio::sync::watch::Sender<u64>,
}

struct Output {
    queue: mpsc::Receiver<RelayBlock>,
    pending: Vec<u8>,
    offset: usize,
    fence: Option<u64>,
}

// Test a line prefix across OS reads; arbitrary SDK responses/results are never
// parsed or accumulated here. Only the small, fixed-shape control record is read.
const FENCE_PREFIX: &[u8] = br#"{"type":"event","event":"hot_fence","#;
#[derive(Default)]
struct FenceScanner {
    matched: usize,
    control: Vec<u8>,
    skip_line: bool,
}
impl FenceScanner {
    fn scan(&mut self, byte: u8) -> Option<u64> {
        if byte == b'\n' {
            let id = if self.matched == FENCE_PREFIX.len() {
                serde_json::from_slice::<serde_json::Value>(&self.control)
                    .ok()
                    .and_then(|v| v["data"]["deploy_id"].as_u64())
            } else {
                None
            };
            self.matched = 0;
            self.skip_line = false;
            self.control.clear();
            return id;
        }
        if !self.skip_line {
            if self.matched == FENCE_PREFIX.len() {
                self.control.push(byte);
            } else if byte == FENCE_PREFIX[self.matched] {
                self.matched += 1;
                if self.matched == FENCE_PREFIX.len() {
                    self.control.extend_from_slice(FENCE_PREFIX);
                }
            } else {
                self.skip_line = true;
            }
        }
        None
    }
}
enum RelayBlock {
    Bytes(Vec<u8>),
    Fence(u64),
}

// Ownership of the kill handle stays in the keeper registry, never the IPC attachment.
struct OwnedChild {
    last_fence: Arc<AtomicU64>,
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
        let last_fence = Arc::new(AtomicU64::new(0));
        let scanned = last_fence.clone();
        std::thread::spawn(move || {
            let mut buf = [0; CHUNK];
            let mut scanner = FenceScanner::default();
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut start = 0;
                for (i, byte) in buf[..n].iter().enumerate() {
                    if let Some(id) = scanner.scan(*byte) {
                        scanned.store(id, Ordering::Release);
                        if out_tx
                            .blocking_send(RelayBlock::Bytes(buf[start..=i].to_vec()))
                            .is_err()
                            || out_tx.blocking_send(RelayBlock::Fence(id)).is_err()
                        {
                            return;
                        }
                        start = i + 1;
                    }
                }
                if start < n
                    && out_tx
                        .blocking_send(RelayBlock::Bytes(buf[start..n].to_vec()))
                        .is_err()
                {
                    return;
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
            last_fence,
            kill,
            io: Arc::new(ChildIo {
                stdin: in_tx,
                released: tokio::sync::watch::channel(0).0,
                stdout: AsyncMutex::new(Output {
                    queue: out_rx,
                    pending: Vec::new(),
                    offset: 0,
                    fence: None,
                }),
            }),
        }
    }
}

#[derive(Default, Clone)]
pub(crate) struct BridgeBroker(Arc<Mutex<HashMap<String, OwnedChild>>>, Arc<AsyncMutex<()>>);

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
    /// A cold brain is the unique owner until its control connection closes.
    /// Detaching a single stdio link is *not* a brain exit. The owner connection
    /// is opened before cold startup (including any probe that can spawn Node).
    pub(crate) async fn cold_owner(
        &self,
        mut link: BufReader<impl AsyncRead + AsyncWrite + Unpin>,
    ) -> io::Result<()> {
        let Ok(_owner) = self.1.try_lock() else {
            return status(
                &mut link,
                Some("keeper already has a brain or is reaping it".into()),
            )
            .await;
        };
        self.stop_all().await;
        status(&mut link, None).await?;
        // An unsolicited EOF is a cold shutdown/crash: no hot manifest to adopt.
        let result = link.read_u8().await;
        self.stop_all().await;
        match result {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected cold owner frame",
            )),
        }
    }

    pub(crate) fn own_managed(&self) -> io::Result<tokio::sync::OwnedMutexGuard<()>> {
        self.1
            .clone()
            .try_lock_owned()
            .map_err(|_| io::Error::other("another brain owns the keeper"))
    }
    pub(crate) async fn release_all(
        &self,
        id: u64,
        deployer: Option<&str>,
        line: &str,
        decision: GateDecision,
    ) {
        let children: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(key, c)| {
                key.strip_prefix("session:")
                    .map(|sid| (sid.to_owned(), c.io.clone()))
            })
            .collect();
        let op = match decision {
            GateDecision::Release => "hot_release",
            GateDecision::Terminate => "hot_terminate",
        };
        // A stuck child's bounded stdin must not prevent every other session
        // from seeing the verdict (including during the termination grace).
        futures_util::future::join_all(children.into_iter().map(|(sid, io)| async move {
            let msg = serde_json::json!({"id":format!("keeper-{op}-{id}"),"op":op,"params":{"deploy_id":id,"line":if deployer==Some(sid.as_str()) || matches!(decision, GateDecision::Terminate){Some(line)}else{None}}});
            let send = io.stdin.send(format!("{msg}\n").into_bytes());
            match tokio::time::timeout(std::time::Duration::from_secs(5), send).await {
                Ok(Ok(())) => { io.released.send_replace(id); }
                Ok(Err(_)) => eprintln!("{op} {id}: closed bridge stdin for {sid}"),
                Err(_) => eprintln!("{op} {id}: bridge stdin deadline for {sid}"),
            }
        })).await;
    }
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
            BridgeCommand::BridgeGate {
                bridge_id,
                deploy_id,
                decision,
                line,
            } => {
                let io = self
                    .0
                    .lock()
                    .unwrap()
                    .get(&bridge_id)
                    .map(|child| child.io.clone());
                let Some(io) = io else {
                    return status(&mut link, Some("unknown bridge".into())).await;
                };
                let op = match decision {
                    GateDecision::Release => "hot_release",
                    GateDecision::Terminate => "hot_terminate",
                };
                let frame = serde_json::json!({"op":op,"id":format!("keeper-{op}-{deploy_id}"),
                    "params":{"deploy_id":deploy_id,"line":line}});
                let result = io.stdin.send(format!("{frame}\n").into_bytes()).await;
                if result.is_ok() {
                    io.released.send_replace(deploy_id);
                }
                status(
                    &mut link,
                    result.err().map(|_| "bridge stdin closed".to_owned()),
                )
                .await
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
                    let mut buf = Vec::new();
                    let mut from_brain = BufReader::new(&mut from_brain);
                    loop {
                        buf.clear();
                        if from_brain.read_until(b'\n', &mut buf).await? == 0 {
                            return Ok(());
                        }
                        if !buf.ends_with(b"\n") {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "partial bridge request",
                            ));
                        }
                        // Never interleave keeper control bytes inside a normal stdin RPC.
                        let release = if buf
                            .windows(8)
                            .any(|s| s == b"\"hot_rel" || s == b"\"hot_ter")
                        {
                            serde_json::from_slice::<serde_json::Value>(&buf)
                                .ok()
                                .and_then(|msg| {
                                    matches!(
                                        msg["op"].as_str(),
                                        Some("hot_release" | "hot_terminate")
                                    )
                                    .then(|| msg["params"]["deploy_id"].as_u64())
                                    .flatten()
                                })
                        } else {
                            None
                        };
                        io.stdin.send(std::mem::take(&mut buf)).await.map_err(|_| {
                            io::Error::new(io::ErrorKind::BrokenPipe, "bridge stdin closed")
                        })?;
                        if let Some(id) = release {
                            io.released.send_replace(id);
                        }
                    }
                };
                let outgoing = async {
                    let mut released = io.released.subscribe();
                    loop {
                        if let Some(id) = output.fence {
                            released
                                .wait_for(|finished| *finished == id)
                                .await
                                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
                            output.fence = None;
                        }
                        if output.offset == output.pending.len() {
                            let Some(next) = output.queue.recv().await else {
                                return Ok(());
                            };
                            match next {
                                RelayBlock::Bytes(bytes) => {
                                    output.pending = bytes;
                                    output.offset = 0;
                                }
                                RelayBlock::Fence(id) => {
                                    // Old brain has received the complete marker. Do not send
                                    // *any* suffix into its prefetch buffers. Detach ends this
                                    // link; on explicit rollback the old link can run again.
                                    output.fence = Some(id);
                                    continue;
                                }
                            }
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

    // The old process exited without normal Drop. Active turns have an acknowledged
    // fence; idle SDKs do not and otherwise occupy session:<id> forever.
    pub(crate) async fn reap_unfenced(&self, id: u64) {
        let idle = self
            .0
            .lock()
            .unwrap()
            .extract_if(|_, child| child.last_fence.load(Ordering::Acquire) != id)
            .map(|(_, child)| child)
            .collect::<Vec<_>>();
        let _ = tokio::task::spawn_blocking(move || drop(idle)).await;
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
    async fn hot_fence_stops_suffix_across_attachments_until_release() {
        let data = br#"{"type":"event","event":"delta","text":"not a marker: hot_fence"}
{"type":"event","event":"hot_fence","data":{"deploy_id":23}}
{"type":"event","event":"suffix"}
"#;
        let broker = BridgeBroker::default();
        let child = SpawnedClaudeBridge {
            stdin: Box::new(io::sink()),
            stdout: Box::new(io::Cursor::new(data)),
            kill: Arc::new(|| {}),
        };
        broker
            .0
            .lock()
            .unwrap()
            .insert("session:fixture".into(), OwnedChild::new(child));
        let attach = || BridgeCommand::BridgeAttach {
            bridge_id: "session:fixture".into(),
        };
        let (mut old, closed) = open(&broker, attach()).await;
        assert_eq!(line(&mut old).await, "{\"ok\":true}\n");
        assert!(line(&mut old).await.contains("not a marker"));
        assert!(line(&mut old).await.contains("\"deploy_id\":23"));
        let short = std::time::Duration::from_millis(25);
        assert!(
            tokio::time::timeout(short, line(&mut old)).await.is_err(),
            "suffix forwarded to old reader"
        );
        drop(old);
        closed.await.unwrap().unwrap();

        let (killed, mut idle_gone) = tokio::sync::mpsc::unbounded_channel();
        broker.0.lock().unwrap().insert(
            "session:idle".into(),
            OwnedChild::new(SpawnedClaudeBridge {
                stdin: Box::new(io::sink()),
                stdout: Box::new(io::empty()),
                kill: Arc::new(move || {
                    let _ = killed.send(());
                }),
            }),
        );
        broker.reap_unfenced(23).await;
        assert_eq!(idle_gone.recv().await, Some(()));
        assert!(!broker.0.lock().unwrap().contains_key("session:idle"));
        let (mut new, ended) = open(&broker, attach()).await;
        assert_eq!(line(&mut new).await, "{\"ok\":true}\n");
        assert!(
            tokio::time::timeout(short, line(&mut new)).await.is_err(),
            "pre-GO adopter consumed suffix"
        );
        broker
            .release_all(23, None, "", GateDecision::Release)
            .await;
        assert_eq!(
            line(&mut new).await,
            "{\"type\":\"event\",\"event\":\"suffix\"}\n"
        );
        assert_eq!(line(&mut new).await, "");
        ended.await.unwrap().unwrap();
    }

    #[test]
    fn hot_fence_scanner_does_not_parse_other_frames() {
        let mut s = FenceScanner::default();
        let huge = std::iter::repeat_n(b'x', 1024 * 1024);
        assert!(huge.filter_map(|b| s.scan(b)).next().is_none());
        assert!(s.control.is_empty());
        let fence = br#"
{"type":"event","event":"hot_fence","data":{"deploy_id":42}}
"#;
        assert_eq!(
            fence
                .chunks(3)
                .flat_map(|chunk| chunk.iter())
                .filter_map(|b| s.scan(*b))
                .collect::<Vec<_>>(),
            [42]
        );
    }

    #[tokio::test]
    async fn hot_cold_owner_eof_reaps_old_bridges_without_stealing_a_live_brain() {
        let broker = BridgeBroker::default();
        let owner = || {
            let (server, client) = tokio::io::duplex(4096);
            let broker = broker.clone();
            let task = tokio::spawn(async move { broker.cold_owner(BufReader::new(server)).await });
            (BufReader::new(client), task)
        };
        let (mut old, old_gone) = owner();
        assert_eq!(line(&mut old).await, "{\"ok\":true}\n");

        let (killed, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let child = SpawnedClaudeBridge {
            stdin: Box::new(io::sink()),
            stdout: Box::new(io::empty()),
            kill: Arc::new(move || {
                let _ = killed.send(());
            }),
        };
        broker
            .0
            .lock()
            .unwrap()
            .insert("old".to_owned(), OwnedChild::new(child));
        let (mut rival, refused) = owner();
        assert!(line(&mut rival).await.contains("already has a brain"));
        refused.await.unwrap().unwrap();
        assert!(seen.try_recv().is_err());
        drop(old);
        old_gone.await.unwrap().unwrap();
        assert_eq!(seen.recv().await, Some(()));
        assert!(!broker.0.lock().unwrap().contains_key("old"));

        let (mut replacement, released) = owner();
        assert_eq!(line(&mut replacement).await, "{\"ok\":true}\n");
        drop(replacement);
        released.await.unwrap().unwrap();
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
