//! A brain process: its control channel, its release and its end.
use super::{Launch, Phase, BRAIN_REAP, BRAIN_STOP};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

pub(super) type Replies = Arc<Mutex<Lines<BufReader<ChildStdout>>>>;

pub(super) struct Peer {
    pub(super) control_uncertain: bool,
    pub(super) process: Child,
    pub(super) input: Arc<Mutex<ChildStdin>>,
    pub(super) output: Replies,
    pub(super) release: PathBuf,
    pub(super) commit: String,
    #[cfg(windows)]
    _job: harness_tools::JobObject,
}
impl Peer {
    pub(super) fn spawn(release: &Path, launch: &Launch, mode: &str) -> Phase<Self> {
        let release = std::fs::canonicalize(release).map_err(|e| e.to_string())?;
        let meta: Value =
            serde_json::from_slice(&std::fs::read(release.join("deploy-release.json")).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let commit = meta["commit"]
            .as_str()
            .filter(|s| s.len() == 40 && s.bytes().all(|x| x.is_ascii_hexdigit()))
            .ok_or("invalid staged release commit")?
            .to_owned();
        let protocol = harness_server::runtime_bridge::HOT_HANDOFF_VERSION;
        if meta["hot_protocol"] != protocol {
            return Err(format!("release does not declare hot protocol {protocol}; cold deployment required"));
        }
        let mut cmd = Command::new(release.join(if cfg!(windows) { "harness.exe" } else { "harness" }));
        cmd.current_dir(&release)
            .args(["__keeper_brain", mode, &launch.endpoint])
            .arg(&release)
            .args(&launch.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0); // Ctrl+C reaches the keeper only, which stops the brain in order.
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW, not a second Job owner
        #[cfg(windows)]
        let job = harness_tools::JobObject::brain_job().map_err(|e| e.to_string())?;
        let mut process = cmd.spawn().map_err(|e| e.to_string())?;
        #[cfg(windows)]
        job.assign_process(process.raw_handle().ok_or("brain handle missing")?.cast()).map_err(|e| e.to_string())?;
        Ok(Self {
            #[cfg(windows)]
            _job: job,
            control_uncertain: false,
            input: Arc::new(Mutex::new(process.stdin.take().unwrap())),
            output: Arc::new(Mutex::new(BufReader::new(process.stdout.take().unwrap()).lines())),
            process,
            release,
            commit,
        })
    }
    pub(super) async fn send(&mut self, v: Value) -> Phase {
        Self::send_to(self.input.clone(), v).await
    }
    pub(super) async fn send_to(input: Arc<Mutex<ChildStdin>>, v: Value) -> Phase {
        input.lock().await.write_all(format!("{v}\n").as_bytes()).await.map_err(|e| e.to_string())
    }
    pub(super) async fn read(&mut self) -> Phase<Value> {
        Self::read_from(&self.output).await
    }
    pub(super) async fn read_from(output: &Replies) -> Phase<Value> {
        let line = output.lock().await.next_line().await.map_err(|e| e.to_string())?.ok_or("brain control EOF")?;
        serde_json::from_str(&line).map_err(|e| e.to_string())
    }
    /// Outer Err: no complete line was consumed (IO error or EOF).
    /// Inner Err: a line was consumed but is not valid JSON.
    pub(super) async fn read_frame(output: &Replies) -> Phase<Phase<Value>> {
        let line = output.lock().await.next_line().await.map_err(|e| e.to_string())?.ok_or("brain control EOF")?;
        Ok(serde_json::from_str(&line).map_err(|e| e.to_string()))
    }
    pub(super) async fn ack(&mut self) -> Phase<Value> {
        Self::check_ack(self.read().await?)
    }
    pub(super) fn check_ack(msg: Value) -> Phase<Value> {
        if msg["ok"] != true {
            return Err(msg["error"].as_str().unwrap_or("brain refused").to_owned());
        }
        Ok(msg)
    }
    pub(super) async fn request(&mut self, v: Value) -> Phase<Value> {
        self.send(v).await?;
        self.ack().await
    }
    pub(super) async fn reap(&mut self) -> Phase {
        reap(&mut self.process).await
    }
    /// The end of its control channel tells a brain to stop. One that takes too long is killed.
    pub(super) async fn close(self) -> Phase {
        let Self { mut process, input, .. } = self;
        drop(input);
        match timeout(BRAIN_STOP, process.wait()).await {
            Ok(ended) => ended.map(drop).map_err(|e| e.to_string()),
            Err(_) => reap(&mut process).await,
        }
    }
}

async fn reap(process: &mut Child) -> Phase {
    if process.try_wait().map_err(|e| e.to_string())?.is_none() {
        // It leads a group: what it started goes with it, as with the job object on Windows.
        #[cfg(unix)]
        if let Some(pid) = process.id() {
            // SAFETY: `kill` takes no pointers. The brain is not reaped yet, so the group is still its own.
            unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
        }
        process.start_kill().map_err(|e| e.to_string())?;
    }
    timeout(BRAIN_REAP, process.wait())
        .await
        .map_err(|_| "brain exit after terminate deadline")?
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Keep the handle until the OS confirms exit. An unsuccessful reap is not
/// permission to start another writer.
pub(super) async fn reap_peer(slot: &mut Option<Peer>) -> Phase {
    if let Some(peer) = slot.as_mut() {
        peer.reap().await?;
        *slot = None;
    }
    Ok(())
}

/// Cold-start `release`: no manifest and no hot admission deadline.
pub(super) async fn boot(release: &Path, launch: &Launch) -> Phase<(Peer, u32)> {
    let mut peer = Peer::spawn(release, launch, "initial")?;
    peer.send(json!({"op":"start"})).await?;
    if peer.ack().await?["phase"] != "serving" {
        return Err("initial brain did not open admission".into());
    }
    let pid = peer.process.id().ok_or("initial brain exited")?;
    Ok((peer, pid))
}

#[derive(Clone)]
pub(super) struct ReleaseIdentity {
    pub(super) commit: String,
    pub(super) release: PathBuf,
}
impl From<&Peer> for ReleaseIdentity {
    fn from(peer: &Peer) -> Self {
        Self { commit: peer.commit.clone(), release: harness_process::path_for_node(&peer.release).into_owned() }
    }
}
