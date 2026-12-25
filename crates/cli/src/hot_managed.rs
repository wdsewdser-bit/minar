//! Only the explicit managed keeper launcher may replace a serving brain.
//! The keeper supervises OS processes; it never opens SQLite or decodes an actor manifest.
mod deploy_state;
mod deployment;
mod launch;
mod peer;

pub(crate) use launch::Launch;

use crate::{
    hot_bridge::{BridgeBroker, GateDecision},
    hot_http::HttpBroker,
    hot_process::ProcessBroker,
    hot_switch::{DeployStatus, Health, StatusBook},
};
use deployment::Deployment;
use launch::probe_healthz;
use peer::{boot, Peer, ReleaseIdentity, Replies};
use serde_json::{json, Value};
use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{timeout, timeout_at, Instant},
};

type Phase<T = ()> = Result<T, String>;

/// Cold startup after a failed switch. Far above the 30 s hot admission limit,
/// but bounded: cold deployment stays refused while this holds the slot.
const RECOVERY_START: Duration = Duration::from_secs(180);
const BRAIN_REAP: Duration = Duration::from_secs(5);
/// How long a brain may take to end its turns and children when the keeper stops.
const BRAIN_STOP: Duration = Duration::from_secs(10);
/// A release that failed to stay up this many restarts in a row is abandoned for the previous one.
const RESTARTS_PER_RELEASE: u32 = 3;
/// A restarted brain must also answer healthz within this long, or it counts as a failed start.
const RESTART_HEALTH: Duration = Duration::from_secs(20);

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
            serving: std::sync::RwLock::new(Serving {
                pid: Some(pid),
                current: identity,
                previous: None,
                fallback_reason: None,
            }),
            cutover_timeouts: CutoverTimeouts::default(),
        }))
    }
    /// Watches the brain and starts it again when it ends. Returns the reason when nothing serves any more.
    pub(crate) async fn supervise(self: Arc<Self>) -> String {
        let mut failures = 0;
        let mut stable_since = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // Deployment holds this slot from arm through GO/abort and recovery.
            let Ok(mut slot) = self.active.try_lock() else { continue };
            let Some(peer) = slot.as_mut() else {
                return "the last deployment left no serving brain; cold deployment required".into();
            };
            match peer.process.try_wait() {
                Ok(None) => {
                    if stable_since.elapsed() >= Duration::from_secs(60) {
                        failures = 0;
                    }
                    continue;
                }
                Err(e) => {
                    eprintln!("Cannot verify brain exit: {e}");
                    continue;
                }
                Ok(Some(status)) => eprintln!("Serving brain exited: {status}"),
            }
            let release = peer.release.clone();
            *slot = None;
            self.serving.write().unwrap().pid = None;
            self.broker.stop_all().await;
            match self.restart(release, &mut failures).await {
                Ok(peer) => *slot = Some(peer),
                Err(reason) => return reason,
            }
            stable_since = Instant::now();
        }
    }

    /// Starts `release` again, and the one that served before it when that does not stay up.
    async fn restart(&self, mut release: PathBuf, failures: &mut u32) -> Phase<Peer> {
        let mut fell_back = false;
        loop {
            if *failures >= RESTARTS_PER_RELEASE {
                // The same release keeps failing: stop relaunching it and use the
                // release that served before it (once).
                let previous = self.serving.read().unwrap().previous.clone();
                let Some(fallback) = previous.filter(|f| !fell_back && f.release != release) else {
                    return Err("brain restart limit reached; cold deployment required".into());
                };
                let reason = format!(
                    "release {} failed to stay up in {failures} consecutive restarts; starting previous release {}",
                    release.display(),
                    fallback.commit
                );
                eprintln!("{reason}");
                self.serving.write().unwrap().fallback_reason = Some(reason);
                release = fallback.release;
                fell_back = true;
                *failures = 0;
            }
            tokio::time::sleep(Duration::from_secs(1 << *failures)).await;
            *failures += 1;
            self.http.cancel_all_streams();
            self.processes.stop_all().await;
            let (mut peer, pid) = match timeout(RECOVERY_START, boot(&release, &self.launch)).await {
                Ok(Ok(started)) => started,
                Ok(Err(e)) => {
                    eprintln!("Brain restart {failures} failed: {e}");
                    continue;
                }
                Err(_) => {
                    eprintln!("Brain restart {failures} timed out");
                    continue;
                }
            };
            // Booted is not healthy: a restarted brain must answer healthz too.
            if let Some(url) = &self.launch.health_url {
                if probe_healthz(url, RESTART_HEALTH).await == Health::Unresponsive {
                    eprintln!("Brain restart {failures}: {} did not answer healthz; killing it", peer.commit);
                    peer.reap().await.map_err(|e| format!("unresponsive restarted brain not confirmed dead: {e}"))?;
                    continue;
                }
            }
            eprintln!("Restarted serving brain {pid} ({})", peer.commit);
            if fell_back {
                let identity = ReleaseIdentity::from(&peer);
                // The failed release is not a rollback target.
                {
                    let mut serving = self.serving.write().unwrap();
                    serving.current = identity.clone();
                    serving.previous = None;
                }
                self.save_state(&identity, &identity, pid);
            }
            self.serving.write().unwrap().pid = Some(pid);
            return Ok(peer);
        }
    }

    /// Lets the brain end its turns and children, then makes sure that it is gone. The keeper has to answer requests
    /// meanwhile: the brain asks it to stop processes.
    pub(crate) async fn stop(&self) {
        let Ok(mut slot) = timeout(BRAIN_REAP, self.active.lock()).await else { return };
        if let Some(peer) = slot.take() {
            if let Err(e) = peer.close().await {
                eprintln!("Cannot stop the brain: {e}");
            }
        }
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
        let mut slot =
            self.active.clone().try_lock_owned().map_err(|_| "another hot deploy is in progress".to_string())?;
        let old = slot.as_mut().ok_or("no serving brain")?;
        if old.control_uncertain {
            return Err("control acknowledgement unresolved; waiting for the serving process".into());
        }
        let destination = std::fs::canonicalize(release).map_err(|e| e.to_string())?;
        // The cold launcher owns the first state write. Do not race it before
        // it has published this keeper's identity.
        let deploy_state = self
            .launch
            .deploy_state
            .as_deref()
            .map(|path| deploy_state::DeployState::load(path, &self.launch.endpoint))
            .transpose()
            .map_err(|e| format!("cannot read managed deploy state: {e}"))?;
        let id = self.book.queue();
        if let Some(session) = &deployer {
            if let Err(reason) = self.arm(old, id, session).await {
                self.book.finish(id, DeployStatus::NotSwitched { reason: reason.clone() });
                return Err(reason);
            }
        }
        let old = slot.take().unwrap();
        let deployment = Deployment {
            manager: self.clone(),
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
        tokio::spawn(deployment.run(slot));
        Ok(json!({"ok":true,"status":"queued","deploy_id":id}))
    }

    /// Parks the turn that asks for the deployment, so that its answer reaches it after the switch.
    async fn arm(&self, old: &mut Peer, id: u64, session: &str) -> Phase {
        let deadline = Instant::now() + self.cutover_timeouts.arm;
        let arm = json!({"op":"arm","deploy_id":id,"session":session});
        // A timed out write_all may already have sent a prefix. Keep the
        // same future alive; never resend the frame or interleave abort.
        let mut send = Box::pin(Peer::send_to(old.input.clone(), arm));
        let (answer, pending_send) = match timeout_at(deadline, &mut send).await {
            Ok(Ok(())) => (timeout_at(deadline, old.ack()).await, None),
            Ok(Err(e)) => (Ok(Err(e)), None),
            Err(elapsed) => (Err(elapsed), Some(send)),
        };
        let Ok(answer) = answer else {
            let reason = if pending_send.is_some() { "arm send deadline" } else { "arm acknowledgement deadline" };
            old.control_uncertain = true;
            let (active, broker) = (self.active.clone(), self.broker.clone());
            tokio::spawn(disarm_late(active, broker, old.output.clone(), id, session.to_owned(), pending_send));
            return Err(reason.into());
        };
        if let Err(reason) = answer {
            self.broker.release_all(id, None, "", GateDecision::Release).await;
            return Err(reason);
        }
        Ok(())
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
        let started = timeout(RECOVERY_START, boot(release, &self.launch))
            .await
            .unwrap_or_else(|_| Err("startup deadline".into()));
        let (peer, pid) = match started {
            Ok((peer, pid)) => {
                eprintln!("Hot deployment {id} failed; restarted {}", peer.commit);
                (Some(peer), Some(pid))
            }
            Err(reason) => {
                eprintln!(
                    "Hot deployment {id} failed and {} did not restart: {reason}; cold deployment required",
                    current.commit
                );
                (None, None)
            }
        };
        *self.serving.write().unwrap() = Serving { pid, current, previous, fallback_reason: None };
        peer
    }
}

/// An arm command without an answer: waits for the answer and takes the command back, before another deployment can
/// use the control channel.
async fn disarm_late(
    active: Arc<Mutex<Option<Peer>>>,
    broker: BridgeBroker,
    replies: Replies,
    id: u64,
    session: String,
    pending_send: Option<impl Future<Output = Phase>>,
) {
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
        let abort = old.request(json!({"op":"abort","deploy_id":id,"deployer":session,"line":"arm deadline"}));
        if !matches!(timeout(Duration::from_secs(30), abort).await, Ok(Ok(_))) {
            eprintln!("Late arm cleanup failed");
            return;
        }
    }
    old.control_uncertain = false;
}

#[cfg(test)]
mod fault_tests;
