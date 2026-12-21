//! Only the explicit managed keeper launcher may replace a serving brain.
//! The keeper supervises OS processes; it never opens SQLite or decodes an actor manifest.
mod deploy_state;

use crate::{
    hot_bridge::{BridgeBroker, GateDecision},
    hot_http::HttpBroker,
    hot_process::ProcessBroker,
    hot_switch::{self, Brain, DeployStatus, Health, Participants, StatusBook},
};
use serde_json::{json, Value};
use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::{timeout, timeout_at, Instant},
};

type Phase<T = ()> = Result<T, String>;

/// Cold startup after a failed switch. Far above the 30 s hot admission limit,
/// but bounded: cold deployment stays refused while this holds the slot.
const RECOVERY_START: Duration = Duration::from_secs(180);
const BRAIN_REAP: Duration = Duration::from_secs(5);
/// A release that failed to stay up this many restarts in a row is abandoned for the previous one.
const RESTARTS_PER_RELEASE: u32 = 3;
/// A restarted brain must also answer healthz within this long, or it counts as a failed start.
const RESTART_HEALTH: Duration = Duration::from_secs(20);
const HEALTH_REQUEST: Duration = Duration::from_secs(3);

struct CutoverTimeouts {
    arm: Duration,
    abort_grace: Duration,
    fence: Duration,
    confirmation: Duration,
    grace: Duration,
    /// Extra real healthz probing after confirmation + grace ran out; then roll back.
    health_grace: Duration,
    validate: Duration,
    detach: Duration,
}

impl Default for CutoverTimeouts {
    fn default() -> Self {
        Self {
            arm: Duration::from_secs(10),
            abort_grace: Duration::from_secs(30),
            // Server-side pre-drain + rendezvous already allow 120s + 20s.
            fence: Duration::from_secs(150),
            confirmation: Duration::from_secs(30),
            grace: Duration::from_secs(30),
            health_grace: Duration::from_secs(30),
            validate: Duration::from_secs(10),
            detach: Duration::from_secs(30),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Launch {
    endpoint: String,
    args: Vec<String>,
    deploy_state: Option<PathBuf>,
    /// Where the brain answers /healthz; None when the port is not known.
    health_url: Option<String>,
}

/// One real HTTP probe; only a 2xx answer counts. A deadlocked brain accepts nothing or never replies.
async fn healthz_ok(url: &str) -> bool {
    let Ok(client) = reqwest::Client::builder().no_proxy().timeout(HEALTH_REQUEST).build() else {
        return false;
    };
    matches!(client.get(url).send().await, Ok(r) if r.status().is_success())
}

/// Poll until the first answer or the deadline.
async fn probe_healthz(url: &str, within: Duration) -> Health {
    let deadline = Instant::now() + within;
    loop {
        if healthz_ok(url).await {
            return Health::Responsive;
        }
        if Instant::now() >= deadline {
            return Health::Unresponsive;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

impl Launch {
    pub fn new(endpoint: &str, args: &[String]) -> Phase<Self> {
        // Relative data/config paths must not suddenly resolve inside the new release.
        let mut iter = args.iter();
        let mut out = Vec::new();
        let mut deploy_state = None;
        let mut port = None;
        while let Some(flag) = iter.next() {
            match flag.as_str() {
                "--save-lan" | "--web-dist" | "--keeper-ipc" => {
                    return Err(format!("{flag} is not a managed-serve option"))
                }
                "--no-open" => (),
                "--deploy-state" => {
                    let v = iter.next().ok_or("missing value for --deploy-state")?;
                    deploy_state = Some(std::path::absolute(v).map_err(|e| e.to_string())?);
                }
                "--lan" => out.push(flag.clone()),
                "--port" | "--config" | "--data-dir" | "--auth-dir" | "--host" | "--origin"
                | "--lan-address" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| format!("missing value for {flag}"))?;
                    let value = if matches!(flag.as_str(), "--config" | "--data-dir" | "--auth-dir")
                    {
                        std::path::absolute(v)
                            .map_err(|e| e.to_string())?
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        v.clone()
                    };
                    if flag == "--port" {
                        port = value.parse::<u16>().ok().filter(|&p| p != 0);
                    }
                    out.extend([flag.clone(), value]);
                }
                _ => return Err(format!("unknown managed serve option {flag}")),
            }
        }
        let endpoint = if cfg!(unix) {
            std::path::absolute(endpoint)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .into_owned()
        } else {
            endpoint.to_owned()
        };
        // `serve` always binds 127.0.0.1:{port}; `--host` only configures the HTTP Host allowlist
        // (and may contain a port such as `127.0.0.1:8787` or a hostname such as `minar.local`).
        let health_url = port.map(|port| format!("http://127.0.0.1:{port}/healthz"));
        Ok(Self {
            endpoint,
            args: out,
            deploy_state,
            health_url,
        })
    }
}

type Replies = Arc<Mutex<Lines<BufReader<ChildStdout>>>>;

struct Peer {
    control_uncertain: bool,
    process: Child,
    input: Arc<Mutex<ChildStdin>>,
    output: Replies,
    release: PathBuf,
    commit: String,
    #[cfg(windows)]
    _job: harness_tools::JobObject,
}
impl Peer {
    fn spawn(release: &Path, launch: &Launch, mode: &str) -> Phase<Self> {
        let release = std::fs::canonicalize(release).map_err(|e| e.to_string())?;
        let meta: Value = serde_json::from_slice(
            &std::fs::read(release.join("deploy-release.json")).map_err(|e| e.to_string())?,
        )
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
        let mut cmd = Command::new(release.join(if cfg!(windows) {
            "harness.exe"
        } else {
            "harness"
        }));
        cmd.current_dir(&release)
            .args(["__keeper_brain", mode, &launch.endpoint])
            .arg(&release)
            .args(&launch.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW, not a second Job owner
        #[cfg(windows)]
        let job = harness_tools::JobObject::brain_job().map_err(|e| e.to_string())?;
        let mut process = cmd.spawn().map_err(|e| e.to_string())?;
        #[cfg(windows)]
        job.assign_process(process.raw_handle().ok_or("brain handle missing")?.cast())
            .map_err(|e| e.to_string())?;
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
    async fn send(&mut self, v: Value) -> Phase {
        Self::send_to(self.input.clone(), v).await
    }
    async fn send_to(input: Arc<Mutex<ChildStdin>>, v: Value) -> Phase {
        input.lock().await
            .write_all(format!("{v}\n").as_bytes())
            .await
            .map_err(|e| e.to_string())
    }
    async fn read(&mut self) -> Phase<Value> {
        Self::read_from(&self.output).await
    }
    async fn read_from(output: &Replies) -> Phase<Value> {
        let line = output.lock().await.next_line()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("brain control EOF")?;
        serde_json::from_str(&line).map_err(|e| e.to_string())
    }
    /// Outer Err: no complete line was consumed (IO error or EOF).
    /// Inner Err: a line was consumed but is not valid JSON.
    async fn read_frame(output: &Replies) -> Phase<Phase<Value>> {
        let line = output.lock().await.next_line()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("brain control EOF")?;
        Ok(serde_json::from_str(&line).map_err(|e| e.to_string()))
    }
    async fn ack(&mut self) -> Phase<Value> {
        Self::check_ack(self.read().await?)
    }
    fn check_ack(msg: Value) -> Phase<Value> {
        if msg["ok"] != true {
            return Err(msg["error"].as_str().unwrap_or("brain refused").to_owned());
        }
        Ok(msg)
    }
    async fn request(&mut self, v: Value) -> Phase<Value> {
        self.send(v).await?;
        self.ack().await
    }
    async fn reap(&mut self) -> Phase {
        if self
            .process
            .try_wait()
            .map_err(|e| e.to_string())?
            .is_none()
        {
            self.process.start_kill().map_err(|e| e.to_string())?;
        }
        timeout(BRAIN_REAP, self.process.wait())
            .await
            .map_err(|_| "brain exit after terminate deadline")?
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Keep the handle until the OS confirms exit. An unsuccessful reap is not
/// permission to start another writer.
async fn reap_peer(slot: &mut Option<Peer>) -> Phase {
    if let Some(peer) = slot.as_mut() {
        peer.reap().await?;
        *slot = None;
    }
    Ok(())
}

/// Cold-start `release`: no manifest and no hot admission deadline.
async fn boot(release: &Path, launch: &Launch) -> Phase<(Peer, u32)> {
    let mut peer = Peer::spawn(release, launch, "initial")?;
    peer.send(json!({"op":"start"})).await?;
    if peer.ack().await?["phase"] != "serving" {
        return Err("initial brain did not open admission".into());
    }
    let pid = peer.process.id().ok_or("initial brain exited")?;
    Ok((peer, pid))
}

#[derive(Clone)]
struct ReleaseIdentity {
    commit: String,
    release: PathBuf,
}
impl From<&Peer> for ReleaseIdentity {
    fn from(peer: &Peer) -> Self {
        Self { commit: peer.commit.clone(), release: harness_process::path_for_node(&peer.release).into_owned() }
    }
}

struct Serving {
    pid: Option<u32>,
    // Retain successful release identities while the listener is between brains.
    current: ReleaseIdentity,
    previous: Option<ReleaseIdentity>,
    // Why the keeper started a different release than the one that was serving.
    fallback_reason: Option<String>,
}

pub(crate) struct Manager {
    launch: Launch,
    active: Arc<Mutex<Option<Peer>>>,
    book: Arc<StatusBook>,
    broker: BridgeBroker,
    processes: ProcessBroker,
    http: HttpBroker,
    serving: std::sync::RwLock<Serving>,
    cutover_timeouts: CutoverTimeouts,
}
impl Manager {
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn start(
        launch: Launch,
        release: &Path,
        book: Arc<StatusBook>,
        broker: BridgeBroker,
        processes: ProcessBroker,
    ) -> Phase<Arc<Self>> {
        Self::start_with_http(launch, release, book, broker, processes, HttpBroker::new()).await
    }

    pub async fn start_with_http(
        launch: Launch,
        release: &Path,
        book: Arc<StatusBook>,
        broker: BridgeBroker,
        processes: ProcessBroker,
        http: HttpBroker,
    ) -> Phase<Arc<Self>> {
        let (peer, pid) = boot(release, &launch).await?;
        let identity = ReleaseIdentity::from(&peer);
        Ok(Arc::new(Self {
            launch,
            active: Arc::new(Mutex::new(Some(peer))),
            book,
            broker,
            processes,
            http,
            serving: std::sync::RwLock::new(Serving { pid: Some(pid), current: identity, previous: None, fallback_reason: None }),
            cutover_timeouts: CutoverTimeouts::default(),
        }))
    }
    pub(crate) fn supervise(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut failures = 0;
            let mut stable_since = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(manager) = weak.upgrade() else { break };
                // Deployment holds this slot from arm through GO/abort and recovery.
                let Ok(mut slot) = manager.active.try_lock() else { continue };
                let Some(peer) = slot.as_mut() else { continue };
                match peer.process.try_wait() {
                    Ok(None) => {
                        if stable_since.elapsed() >= Duration::from_secs(60) { failures = 0; }
                        continue;
                    }
                    Err(e) => { eprintln!("Cannot verify brain exit: {e}"); continue; }
                    Ok(Some(status)) => eprintln!("Serving brain exited: {status}"),
                }
                let mut release = peer.release.clone();
                let mut fell_back = false;
                *slot = None;
                manager.serving.write().unwrap().pid = None;
                manager.broker.stop_all().await;
                loop {
                    if failures >= RESTARTS_PER_RELEASE {
                        // The same release keeps failing: stop relaunching it and use the
                        // release that served before it (once).
                        let fallback = manager.serving.read().unwrap().previous.clone()
                            .filter(|f| !fell_back && f.release != release);
                        let Some(fallback) = fallback else {
                            eprintln!("Brain restart limit reached; cold deployment required");
                            return;
                        };
                        let reason = format!(
                            "release {} failed to stay up in {failures} consecutive restarts; starting previous release {}",
                            release.display(), fallback.commit
                        );
                        eprintln!("{reason}");
                        manager.serving.write().unwrap().fallback_reason = Some(reason);
                        release = fallback.release;
                        fell_back = true;
                        failures = 0;
                    }
                    tokio::time::sleep(Duration::from_secs(1 << failures)).await;
                    failures += 1;
                    manager.http.cancel_all_streams();
                    manager.processes.stop_all().await;
                    match timeout(RECOVERY_START, boot(&release, &manager.launch)).await {
                        Ok(Ok((mut peer, pid))) => {
                            // Booted is not healthy: a restarted brain must answer healthz too.
                            if let Some(url) = &manager.launch.health_url {
                                if probe_healthz(url, RESTART_HEALTH).await == Health::Unresponsive {
                                    eprintln!("Brain restart {failures}: {} did not answer healthz; killing it", peer.commit);
                                    if let Err(e) = peer.reap().await {
                                        eprintln!("Unresponsive restarted brain not confirmed dead: {e}; restart loop stopped");
                                        return;
                                    }
                                    continue;
                                }
                            }
                            eprintln!("Restarted serving brain {pid} ({})", peer.commit);
                            if fell_back {
                                let identity = ReleaseIdentity::from(&peer);
                                // The failed release is not a rollback target.
                                {
                                    let mut serving = manager.serving.write().unwrap();
                                    serving.current = identity.clone();
                                    serving.previous = None;
                                }
                                manager.save_state(&identity, &identity, pid);
                            }
                            manager.serving.write().unwrap().pid = Some(pid);
                            *slot = Some(peer);
                            stable_since = Instant::now();
                            break;
                        }
                        Ok(Err(e)) => eprintln!("Brain restart {failures} failed: {e}"),
                        Err(_) => eprintln!("Brain restart {failures} timed out"),
                    }
                }
            }
        });
    }

    /// Rewrite the cold-launch descriptor after the keeper itself changed the serving release.
    fn save_state(&self, current: &ReleaseIdentity, previous: &ReleaseIdentity, pid: u32) {
        let Some(path) = self.launch.deploy_state.as_deref() else { return };
        let saved = deploy_state::DeployState::load(path, &self.launch.endpoint)
            .and_then(|state| state.save(current, previous, pid));
        if let Err(error) = saved {
            eprintln!("Cannot record the restored release in deploy state: {error}");
        }
    }

    pub(crate) fn status(&self) -> Value {
        let switching = self.active.try_lock().is_err();
        let serving = self.serving.read().unwrap();
        json!({
            "ok":true,
            "keeper_pid":std::process::id(),
            "live_deploy_enabled":true,
            "deployment_in_progress":switching,
            "keeper_writes_deploy_state":self.launch.deploy_state.is_some(),
            "brain_pid":serving.pid,
            "brain_commit":serving.pid.map(|_| &serving.current.commit),
            "brain_release":serving.pid.map(|_| &serving.current.release),
            "last_brain_commit":serving.current.commit,
            "last_brain_release":serving.current.release,
            "restart_fallback_reason":serving.fallback_reason,
            "last_deploy_status":self.book.latest().map(|s| s.name()),
            "previous_brain_commit":serving.previous.as_ref().map(|r|&r.commit),
            "previous_brain_release":serving.previous.as_ref().map(|r|&r.release),
        })
    }

    pub async fn queue(self: &Arc<Self>, release: &Path, deployer: Option<String>) -> Phase<Value> {
        let mut slot = self
            .active
            .clone()
            .try_lock_owned()
            .map_err(|_| "another hot deploy is in progress".to_string())?;
        let old = slot.as_mut().ok_or("no serving brain")?;
        if old.control_uncertain {
            return Err("control acknowledgement unresolved; waiting for the serving process".into());
        }
        let destination = std::fs::canonicalize(release).map_err(|e| e.to_string())?;
        // The cold launcher owns the first state write. Do not race it before
        // it has published this keeper's identity.
        let deploy_state = self.launch.deploy_state.as_deref()
            .map(|path| deploy_state::DeployState::load(path, &self.launch.endpoint))
            .transpose()
            .map_err(|e| format!("cannot read managed deploy state: {e}"))?;
        let id = self.book.queue();
        if let Some(session) = &deployer {
            let deadline = Instant::now() + self.cutover_timeouts.arm;
            let arm = json!({"op":"arm","deploy_id":id,"session":session});
            // A timed out write_all may already have sent a prefix. Keep the
            // same future alive; never resend the frame or interleave abort.
            let mut send = Box::pin(Peer::send_to(old.input.clone(), arm));
            let (result, pending_send) = match timeout_at(deadline, &mut send).await {
                Ok(Ok(())) => (timeout_at(deadline, old.ack()).await, None),
                Ok(Err(e)) => (Ok(Err(e)), None),
                Err(elapsed) => (Err(elapsed), Some(send)),
            };
            if result.is_err() {
                let reason = if pending_send.is_some() {
                    "arm send deadline"
                } else {
                    "arm acknowledgement deadline"
                }.to_string();
                self.book.finish(id, DeployStatus::NotSwitched { reason: reason.clone() });
                // Drain in order and disarm before another deployment can issue commands.
                let session = session.clone();
                old.control_uncertain = true;
                let replies = old.output.clone();
                let active = self.active.clone();
                let broker = self.broker.clone();
                tokio::spawn(async move {
                    if let Some(send) = pending_send {
                        if let Err(e) = send.await {
                            eprintln!("Late arm send failed: {e}");
                            return;
                        }
                    }
                    let reply = Peer::read_from(&replies).await;
                    broker.release_all(id, None, "", GateDecision::Release).await;
                    let mut slot = active.lock().await;
                    let Some(old) = slot.as_mut().filter(|p| Arc::ptr_eq(&p.output, &replies)) else { return };
                    let Ok(msg) = reply else { return };
                    if msg["ok"] == true {
                        let abort = old.request(json!({"op":"abort","deploy_id":id,
                            "deployer":session,"line":"arm deadline"}));
                        if !matches!(timeout(Duration::from_secs(30), abort).await, Ok(Ok(_))) {
                            eprintln!("Late arm cleanup failed");
                            return;
                        }
                    }
                    old.control_uncertain = false;
                });
                return Err(reason);
            }
            if let Err(reason) = result.unwrap() {
                self.broker.release_all(id, None, "", GateDecision::Release).await;
                self.book.finish(
                    id,
                    DeployStatus::NotSwitched {
                        reason: reason.clone(),
                    },
                );
                return Err(reason);
            }
        }
        // What was serving before this switch, in case it has to be started again.
        let (current, previous) = {
            let serving = self.serving.read().unwrap();
            (serving.current.clone(), serving.previous.clone())
        };
        let manager = self.clone();
        tokio::spawn(async move {
            let old = slot.take().unwrap();
            let mut p = Deployment {
                manager: manager.clone(),
                id,
                deployer,
                previous_release: old.release.clone(),
                old_commit: old.commit.clone(),
                deploy_state,
                active: Some(old),
                candidate: None,
                replacement: None,
                destination,
                old_known_serving: true,
                fence_reply_pending: false,
                pending_confirmation: None,
            };
            let result = hot_switch::switch(&manager.book, id, &mut p).await;
            if let DeployStatus::RecoveryFailed { reason } | DeployStatus::RolledBack { reason } = &result {
                // Do not cold-start over a brain whose exit could not be confirmed.
                match p.reap_failed_brains().await {
                    Ok(()) => {
                        let state_was_saved = p.deploy_state.is_none() && manager.launch.deploy_state.is_some();
                        *slot = manager.recover(id, &p.previous_release, current.clone(), previous.clone()).await;
                        if let (true, Some(peer)) = (state_was_saved, slot.as_ref()) {
                            // The hot path had already recorded the new release; undo that.
                            if let Some(pid) = peer.process.id() {
                                let prior = previous.as_ref().unwrap_or(&current);
                                manager.save_state(&current, prior, pid);
                            }
                        }
                    }
                    Err(error) => {
                        let reason = format!("{reason}; {error}; automatic restart skipped");
                        eprintln!("Hot deployment {id}: {reason}");
                        manager.book.finish(id, DeployStatus::RecoveryFailed { reason });
                    }
                }
            } else if let DeployStatus::CommittedUnconfirmed { reason } = &result {
                // Keep the same stream and never replay GO or resume_native.
                // Only an outstanding, unread reply makes the stream uncertain.
                // With none pending (the reply was read and refused, or the
                // frame never left), nothing can misorder the next command.
                let peer = p.active.as_mut().unwrap();
                peer.control_uncertain = p.pending_confirmation.is_some();
                eprintln!("Hot deployment {id} committed but unconfirmed: {reason}; no rollback");
                if manager.serving.read().unwrap().pid.is_some() {
                    let line = format!("[部署 {id}] 监听已就绪，恢复确认未到；请核对，不要重复部署。");
                    manager.broker.release_all(id, p.deployer.as_deref(), &line, GateDecision::Release).await;
                }
                *slot = p.active.take();
                if let Some(native) = p.pending_confirmation {
                    // Let observers inspect the uncertain peer. queue rejects it
                    // until the outstanding frame has actually been consumed.
                    let replies = slot.as_ref().unwrap().output.clone();
                    drop(slot);
                    let frame = Peer::read_frame(&replies).await;
                    // A complete line was consumed (even a refusal or garbage):
                    // the stream is back in step. Only EOF/IO errors leave it unknown.
                    let consumed = frame.is_ok();
                    let late = frame.and_then(|f| f).and_then(Peer::check_ack);
                    let mut slot = manager.active.lock().await;
                    // The supervisor may already have replaced an exited writer.
                    if !slot.as_ref().is_some_and(|peer| Arc::ptr_eq(&peer.output, &replies)) { return; }
                    let peer = slot.take().unwrap();
                    let fallback = peer.release != p.destination;
                    p.active = Some(peer);
                    let refusal = fallback.then_some("candidate refused; previous release resumed");
                    let confirmed = async {
                        let ack = late?;
                        if !native {
                            p.publish_serving(ack)?;
                            p.release_native_after_go(refusal).await?;
                        }
                        Phase::Ok(())
                    }.await;
                    match confirmed {
                        Ok(()) => {
                            p.active.as_mut().unwrap().control_uncertain = false;
                            let (status, line) = match refusal {
                                None => (DeployStatus::Switched, "late switch confirmed"),
                                Some(reason) => (DeployStatus::NotSwitched { reason: reason.into() }, reason),
                            };
                            manager.book.finish(id, status);
                            if !native {
                                manager.broker.release_all(id, p.deployer.as_deref(), line, GateDecision::Release).await;
                            }
                        }
                        Err(e) => {
                            if consumed {
                                p.active.as_mut().unwrap().control_uncertain = false;
                            }
                            eprintln!("Late deployment {id} confirmation failed: {e}");
                        }
                    }
                    *slot = p.active.take();
                }
            } else {
                let line = match &result {
                    DeployStatus::Switched => format!(
                        "[部署 {id}] 已切换到 {}。可验证当前服务版本。",
                        p.active.as_ref().unwrap().commit
                    ),
                    DeployStatus::NotSwitched { reason } => {
                        format!("[部署 {id}] 未切换：{reason}；当前仍为 {}。", p.old_commit)
                    }
                    _ => unreachable!(),
                };
                // A pre-detach abort may have lost the brain's RPC or its turn
                // registration. Also release keeper-owned relays on refusal;
                // the bridge matches the deployment id and release is idempotent.
                manager.broker.release_all(id, p.deployer.as_deref(), &line, GateDecision::Release).await;
                *slot = p.active.take();
            }
        });
        Ok(json!({"ok":true,"status":"queued","deploy_id":id}))
    }

    /// A failed switch leaves no brain. Cold-start the release that was serving:
    /// the manifest is spent once GO is sent, and hot preflight only admits a
    /// release with the same schema, so this one can still open the database.
    async fn recover(
        &self,
        id: u64,
        release: &Path,
        current: ReleaseIdentity,
        previous: Option<ReleaseIdentity>,
    ) -> Option<Peer> {
        // Treat this like a keeper restart; a leftover `browser` would also block the new brain's own.
        self.http.cancel_all_streams();
        self.processes.stop_all().await;
        let started = tokio::time::timeout(RECOVERY_START, boot(release, &self.launch))
            .await
            .unwrap_or_else(|_| Err("startup deadline".into()));
        let (peer, pid) = match started {
            Ok((peer, pid)) => {
                eprintln!("Hot deployment {id} failed; restarted {}", peer.commit);
                (Some(peer), Some(pid))
            }
            Err(reason) => {
                eprintln!("Hot deployment {id} failed and {} did not restart: {reason}; cold deployment required", current.commit);
                (None, None)
            }
        };
        *self.serving.write().unwrap() = Serving { pid, current, previous, fallback_reason: None };
        peer
    }
}

struct Deployment {
    manager: Arc<Manager>,
    id: u64,
    deployer: Option<String>,
    previous_release: PathBuf,
    old_commit: String,
    deploy_state: Option<deploy_state::DeployState>,
    destination: PathBuf,
    active: Option<Peer>,
    candidate: Option<Peer>,
    replacement: Option<Peer>,
    old_known_serving: bool,
    /// The fence was sent but its reply, ok or not, has not been read yet.
    fence_reply_pending: bool,
    // None: no outstanding reply. Some(false): serving. Some(true): resume_native.
    pending_confirmation: Option<bool>,
}
impl Deployment {
    fn publish_serving(&self, ack: Value) -> Phase {
        if ack["phase"] != "serving" {
            return Err("adopter did not start serving after GO".into());
        }
        let peer = self.active.as_ref().unwrap();
        let pid = peer.process.id().ok_or("adopter exited")?;
        let mut serving = self.manager.serving.write().unwrap();
        let identity = ReleaseIdentity::from(peer);
        if identity.release != serving.current.release {
            serving.previous = Some(std::mem::replace(&mut serving.current, identity));
        }
        serving.pid = Some(pid);
        Ok(())
    }

    fn peer(&mut self, target: Brain) -> &mut Option<Peer> {
        match target {
            Brain::Candidate => &mut self.candidate,
            Brain::Previous => &mut self.replacement,
        }
    }

    async fn reap_failed_brains(&mut self) -> Phase {
        let mut errors = Vec::new();
        for (name, peer) in [
            ("active", &mut self.active),
            ("candidate", &mut self.candidate),
            ("replacement", &mut self.replacement),
        ] {
            if let Err(e) = reap_peer(peer).await {
                errors.push(format!("cannot confirm {name} brain exit: {e}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}
impl Participants for Deployment {
    async fn prepare(&mut self) -> Phase {
        self.candidate = Some(Peer::spawn(
            &self.destination,
            &self.manager.launch,
            "standby",
        )?);
        self.candidate
            .as_mut()
            .unwrap()
            .send(json!({"op":"start"}))
            .await?;
        let ready = self.candidate.as_mut().unwrap().ack().await?;
        if ready["phase"] != "prepared" {
            return Err("candidate not prepared".into());
        }
        Ok(())
    }
    async fn release(&mut self) -> Phase<Vec<u8>> {
        let old = self.active.as_mut().unwrap();
        let deadline = Instant::now() + self.manager.cutover_timeouts.fence;
        // A partial command frame cannot safely be followed by an abort.
        self.old_known_serving = false;
        timeout_at(deadline, old.send(json!({"op":"fence","deploy_id":self.id})))
            .await.map_err(|_| "old fence send deadline")??;
        self.old_known_serving = true;
        self.fence_reply_pending = true;
        let fenced = timeout_at(deadline, old.ack()).await.map_err(|_| "old fence acknowledgement deadline")?;
        self.fence_reply_pending = false;
        let manifest = match fenced {
            Ok(v) => v["manifest"]
                .as_str()
                .ok_or("missing handoff manifest")?
                .as_bytes()
                .to_vec(),
            Err(reason) => return Err(reason),
        };
        // The new executable must recognize the manifest before the old writer is told to exit.
        let m = std::str::from_utf8(&manifest).map_err(|e| e.to_string())?;
        let candidate = self.candidate.as_mut().unwrap();
        timeout(
            self.manager.cutover_timeouts.validate,
            candidate.request(json!({"op":"validate","manifest":m})),
        )
        .await
        .map_err(|_| "candidate validate deadline")??;
        self.manager.serving.write().unwrap().pid = None;
        // After detach may have been sent, neither an abort nor replaying the
        // manifest is safe on timeout. The ack and actual exit share one budget.
        self.old_known_serving = false;
        let deadline = Instant::now() + self.manager.cutover_timeouts.detach;
        timeout_at(
            deadline,
            old.request(json!({"op":"detach","deploy_id":self.id,"manifest":m})),
        )
        .await
        .map_err(|_| "old detach acknowledgement deadline")??;
        let status = timeout_at(deadline, old.process.wait())
            .await
            .map_err(|_| "old exit after detach deadline")?
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("old writer did not exit cleanly".into());
        }
        self.active.take();
        self.manager.broker.reap_unfenced(self.id).await;
        Ok(manifest)
    }
    async fn resume_old_after_refusal(&mut self, reason: &str) -> Phase {
        if !self.old_known_serving {
            return Err("old brain no longer confirmed serving".into());
        }
        let line = format!(
            "[部署 {}] 未切换：{}；当前仍为 {}。",
            self.id, reason, self.old_commit
        );
        let old = self.active.as_mut().unwrap();
        old.send(json!({"op":"abort","deploy_id":self.id,"deployer":self.deployer,"line":line})).await?;
        // A slow fence can finish, or fail, after the keeper sent abort. Drain
        // its reply and wait for the actual abort before allowing reuse.
        if std::mem::take(&mut self.fence_reply_pending) {
            let first = old.read().await?;
            if first.get("manifest").is_none() && first["ok"] == true {
                // The fence never answered; this already is the abort reply.
                return Ok(());
            }
        }
        old.ack().await?;
        Ok(())
    }
    async fn attach(&mut self, target: Brain, manifest: &[u8]) -> Phase {
        if target == Brain::Previous {
            self.replacement = Some(Peer::spawn(
                &self.previous_release,
                &self.manager.launch,
                "standby",
            )?);
            self.replacement
                .as_mut()
                .unwrap()
                .send(json!({"op":"start"}))
                .await?;
            self.replacement.as_mut().unwrap().ack().await?;
        }
        let ack=self.peer(target).as_mut().unwrap().request(json!({"op":"attach","manifest":std::str::from_utf8(manifest).map_err(|e|e.to_string())?})).await?;
        if ack["phase"] != "ready" {
            return Err("missing pre-GO ready".into());
        }
        Ok(())
    }
    async fn go(&mut self, target: Brain) -> Phase {
        self.peer(target)
            .as_mut()
            .unwrap()
            .send(json!({"op":"go"}))
            .await?;
        self.active = self.peer(target).take();
        Ok(())
    }
    async fn serving_after_go(&mut self) -> Phase {
        self.pending_confirmation = Some(false);
        let ack = self.active.as_mut().unwrap().ack().await;
        self.pending_confirmation = None;
        let ack = ack?;
        self.publish_serving(ack)
    }
    async fn release_native_after_go(&mut self, reason: Option<&str>) -> Phase {
        let peer = self.active.as_mut().ok_or("missing serving brain")?;
        let id = self.id;
        let line = match reason {
            Some(reason) => format!("[部署 {id}] 未切换：{reason}；当前仍为 {}。", self.old_commit),
            None => format!("[部署 {id}] 已切换到 {}。可验证当前服务版本。", peer.commit),
        };
        if reason.is_none() {
            if let Some(state) = self.deploy_state.take() {
                let current = ReleaseIdentity::from(&*peer);
                let previous = ReleaseIdentity {
                    commit: self.old_commit.clone(),
                    release: harness_process::path_for_node(&self.previous_release).into_owned(),
                };
                let pid = peer.process.id().ok_or("serving brain exited")?;
                if let Err(error) = state.save(&current, &previous, pid) {
                    // GO is irreversible. Keep the serving brain; the external
                    // command verifies the state separately and will report this.
                    eprintln!("Hot deployment {id} switched but deploy state could not be saved: {error}");
                }
            }
        }
        peer.send(json!({"op":"resume_native","deploy_id":id,
            "deployer":self.deployer,"line":line})).await?;
        self.pending_confirmation = Some(true);
        let ack = peer.ack().await;
        self.pending_confirmation = None;
        ack?;
        Ok(())
    }
    fn abort_grace(&self) -> Duration {
        self.manager.cutover_timeouts.abort_grace
    }
    async fn probe_after_go(&mut self) -> Health {
        let Some(url) = self.manager.launch.health_url.clone() else { return Health::Unprobed };
        let grace = self.manager.cutover_timeouts.health_grace;
        eprintln!("Hot deployment {}: no confirmation after GO; probing {url} for {grace:?}", self.id);
        probe_healthz(&url, grace).await
    }
    async fn abandon_unresponsive(&mut self) -> Phase {
        eprintln!("Hot deployment {}: new brain unresponsive after GO; killing it and restoring the previous release", self.id);
        reap_peer(&mut self.active).await
    }
    fn confirmation_budgets(&self) -> (Duration, Duration) {
        let limits = &self.manager.cutover_timeouts;
        (limits.confirmation, limits.grace)
    }
    async fn confirmed_exit(&mut self) -> bool {
        // EOF can precede the OS exit notification by a few milliseconds.
        let Some(peer) = self.active.as_mut() else { return false };
        matches!(timeout(Duration::from_secs(1), peer.process.wait()).await, Ok(Ok(_)))
    }
    async fn reap(&mut self, target: Brain) -> Phase {
        reap_peer(self.peer(target)).await
    }
    async fn terminate_bridges(&mut self) {
        self.manager.serving.write().unwrap().pid = None;
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            self.manager.broker.release_all(
                self.id,
                self.deployer.as_deref(),
                "recovery_failed",
                GateDecision::Terminate,
            ),
        )
        .await;
        // Give Node one bounded cleanup opportunity; never let a parked SDK reach its 600s timeout.
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.manager.broker.stop_all().await;
    }
}

pub(crate) fn frame(value: Value) -> io::Result<()> {
    use std::io::Write;
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{value}")?;
    stdout.flush()
}
pub(crate) type Commands = tokio::sync::mpsc::Receiver<Value>;
pub(crate) fn read_commands() -> Commands {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str(&line) else {
                break;
            };
            if tx.blocking_send(v).is_err() {
                break;
            }
        }
    });
    rx
}

pub(crate) fn reply(result: Result<(), String>) -> Value {
    match result {
        Ok(()) => json!({"ok":true}),
        Err(error) => json!({"ok":false,"error":error}),
    }
}
pub(crate) async fn serve_brain(
    server: harness_server::Server,
    runtime: Arc<harness_server::runtime_bridge::RuntimeService>,
    store: harness_store::Store,
    port: u16,
    sockets: Vec<std::net::SocketAddr>,
    manifest: Option<Vec<u8>>,
    mut commands: Commands,
) -> Result<(), Box<dyn std::error::Error>> {
    let ingress = harness_server::HotWriteGate::default();
    let server = server.with_hot_write_gate(ingress.clone());
    let needs_go = manifest.is_some();
    let (go, proceed) = tokio::sync::oneshot::channel::<()>();
    let (bound, listening) = tokio::sync::oneshot::channel::<()>();
    let (ready, serving) = tokio::sync::oneshot::channel::<()>();
    let r = runtime.clone();
    let writer = store.clone();
    let mut http = tokio::spawn(server.serve_lan_after_go(
        port,
        sockets,
        move |_| {
            let _ = bound.send(());
        },
        async move {
            proceed.await.map_err(io::Error::other)?;
            if let Some(bytes) = manifest {
                writer.activate_hot_writer();
                r.hot_attach_after_go(&bytes)
                    .await
                    .map_err(io::Error::other)?;
            }
            Ok(())
        },
        move || {
            let _ = ready.send(());
        },
        std::future::pending(),
    ));
    tokio::select! {
        b=listening=>b?,
        result=&mut http=>{result??;return Err("server exited before bind".into())}
    }
    if needs_go {
        frame(json!({"ok":true,"phase":"ready"}))?;
        if commands
            .recv()
            .await
            .as_ref()
            .and_then(|x| x["op"].as_str())
            != Some("go")
        {
            return Err("adopter stopped before GO".into());
        }
    }
    go.send(()).map_err(|_| "bound server exited")?;
    tokio::select! {
        x=serving=>x?,
        result=&mut http=>{result??;return Err("server exited before admission".into())}
    }
    frame(json!({"ok":true,"phase":"serving"}))?;
    while let Some(cmd) = tokio::select! {
        cmd = commands.recv() => cmd,
        result = &mut http => { result??; return Err("HTTP server exited".into()); }
    } {
        let id = cmd["deploy_id"].as_u64().ok_or("missing deployment id")?;
        let result = match cmd["op"].as_str() {
            Some("arm") => reply(
                runtime
                    .hot_arm_session(cmd["session"].as_str().ok_or("missing session")?, id)
                    .await,
            ),
            Some("fence") => match runtime.hot_fence_manifest(id, &ingress).await {
                Ok(bytes) => json!({"ok":true,"manifest":String::from_utf8(bytes)?}),
                Err(e) => reply(Err(e)),
            },
            Some("abort") => {
                let result = runtime
                    .hot_abort(
                        id,
                        cmd["deployer"].as_str(),
                        cmd["line"].as_str().unwrap_or("deployment not switched"),
                    )
                    .await;
                ingress.reopen();
                reply(result)
            }
            Some("resume_native") => reply(runtime.hot_resume_native(
                id, cmd["deployer"].as_str(), cmd["line"].as_str()).await),
            Some("detach") => {
                let bytes = cmd["manifest"]
                    .as_str()
                    .ok_or("missing handoff manifest")?
                    .as_bytes();
                runtime.hot_commit_detach(id, bytes).await?;
                // Never run cold teardown here: the continuing SDK query belongs
                // to the keeper. Close the writer before acknowledging, then exit
                // (which also closes HTTP, WS and all other process-owned handles).
                store.shutdown()?;
                frame(json!({"ok":true,"phase":"released"}))?;
                std::process::exit(0);
            }
            _ => return Err("unexpected active brain command".into()),
        };
        frame(result)?;
    }
    // Keeper gone/cold stop. Hot detach is the ONLY path that may skip cleanup.
    http.abort();
    runtime.shutdown_backends(Duration::from_secs(5)).await;
    Ok(())
}

#[cfg(test)]
#[path = "hot_fault_tests.rs"]
mod hot_fault_tests;

#[cfg(test)]
mod launch_tests {
    use super::Launch;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn health_url_uses_loopback_when_host_contains_port() {
        let launch = Launch::new("fixture", &args(&["--port", "8787", "--host", "127.0.0.1:8787"]))
            .unwrap();
        assert_eq!(
            launch.health_url.as_deref(),
            Some("http://127.0.0.1:8787/healthz")
        );
        assert_eq!(
            launch.args,
            args(&["--port", "8787", "--host", "127.0.0.1:8787"])
        );
    }

    #[test]
    fn health_url_uses_loopback_when_host_is_domain_name() {
        let launch =
            Launch::new("fixture", &args(&["--port", "8787", "--host", "minar.local"])).unwrap();
        assert_eq!(
            launch.health_url.as_deref(),
            Some("http://127.0.0.1:8787/healthz")
        );
        assert_eq!(
            launch.args,
            args(&["--port", "8787", "--host", "minar.local"])
        );
    }

    #[test]
    fn health_url_ignores_multiple_hosts_and_requires_nonzero_port() {
        let multi = Launch::new(
            "fixture",
            &args(&[
                "--port",
                "9000",
                "--host",
                "127.0.0.1:9000",
                "--host",
                "minar.local",
                "--host",
                "[::1]:9000",
            ]),
        )
        .unwrap();
        assert_eq!(
            multi.health_url.as_deref(),
            Some("http://127.0.0.1:9000/healthz")
        );

        let no_port = Launch::new("fixture", &args(&["--host", "minar.local"])).unwrap();
        assert_eq!(no_port.health_url, None);

        let zero_port = Launch::new("fixture", &args(&["--port", "0"])).unwrap();
        assert_eq!(zero_port.health_url, None);
    }
}
