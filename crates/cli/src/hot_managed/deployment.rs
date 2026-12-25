//! One hot deployment: what the keeper does with the old and the new brain in each phase of the switch.
use super::{
    deploy_state::DeployState,
    launch::probe_healthz,
    peer::{reap_peer, Peer, ReleaseIdentity},
    Manager, Phase,
};
use crate::{
    hot_bridge::GateDecision,
    hot_switch::{self, Brain, DeployStatus, Health, Participants},
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::OwnedMutexGuard,
    time::{timeout, timeout_at, Instant},
};

pub(super) struct Deployment {
    pub(super) manager: Arc<Manager>,
    pub(super) id: u64,
    pub(super) deployer: Option<String>,
    pub(super) previous_release: PathBuf,
    pub(super) old_commit: String,
    pub(super) deploy_state: Option<DeployState>,
    pub(super) destination: PathBuf,
    pub(super) active: Option<Peer>,
    pub(super) candidate: Option<Peer>,
    pub(super) replacement: Option<Peer>,
    pub(super) old_known_serving: bool,
    /// The fence was sent but its reply, ok or not, has not been read yet.
    pub(super) fence_reply_pending: bool,
    // None: no outstanding reply. Some(false): serving. Some(true): resume_native.
    pub(super) pending_confirmation: Option<bool>,
}
impl Deployment {
    /// Runs the switch to its end. `slot` gets the brain that serves afterwards.
    pub(super) async fn run(mut self, mut slot: OwnedMutexGuard<Option<Peer>>) {
        let (manager, id) = (self.manager.clone(), self.id);
        // What was serving before this switch, in case it has to be started again.
        let (current, previous) = {
            let serving = manager.serving.read().unwrap();
            (serving.current.clone(), serving.previous.clone())
        };
        let result = hot_switch::switch(&manager.book, id, &mut self).await;
        let line = match &result {
            DeployStatus::RecoveryFailed { reason } | DeployStatus::RolledBack { reason } => {
                *slot = self.start_previous(reason, current, previous).await;
                return;
            }
            DeployStatus::CommittedUnconfirmed { reason } => return self.confirm_late(slot, reason).await,
            DeployStatus::Switched => {
                format!(
                    "[Deployment {id}] Switched to {}. You can check the version that is running.",
                    self.active.as_ref().unwrap().commit
                )
            }
            DeployStatus::NotSwitched { reason } => {
                format!("[Deployment {id}] Not switched: {reason}. Still running {}.", self.old_commit)
            }
            _ => unreachable!(),
        };
        // A pre-detach abort may have lost the brain's RPC or its turn
        // registration. Also release keeper-owned relays on refusal;
        // the bridge matches the deployment id and release is idempotent.
        manager.broker.release_all(id, self.deployer.as_deref(), &line, GateDecision::Release).await;
        *slot = self.active.take();
    }

    /// The switch left no brain. Starts the release that was serving, but not over a brain whose exit could not be
    /// confirmed.
    async fn start_previous(
        &mut self,
        reason: &str,
        current: ReleaseIdentity,
        previous: Option<ReleaseIdentity>,
    ) -> Option<Peer> {
        let id = self.id;
        if let Err(error) = self.reap_failed_brains().await {
            let reason = format!("{reason}; {error}; automatic restart skipped");
            eprintln!("Hot deployment {id}: {reason}");
            self.manager.book.finish(id, DeployStatus::RecoveryFailed { reason });
            return None;
        }
        let state_was_saved = self.deploy_state.is_none() && self.manager.launch.deploy_state.is_some();
        let peer = self.manager.recover(id, &self.previous_release, current.clone(), previous.clone()).await;
        if let (true, Some(pid)) = (state_was_saved, peer.as_ref().and_then(|peer| peer.process.id())) {
            // The hot path had already recorded the new release; undo that.
            self.manager.save_state(&current, previous.as_ref().unwrap_or(&current), pid);
        }
        peer
    }

    /// GO is out, but its confirmation is missing. The new brain keeps serving: neither GO nor `resume_native` is ever
    /// sent twice. An answer that is still on its way is read here, however long it takes.
    async fn confirm_late(mut self, mut slot: OwnedMutexGuard<Option<Peer>>, reason: &str) {
        let (manager, id) = (self.manager.clone(), self.id);
        // Only an outstanding, unread reply makes the stream uncertain.
        // With none pending (the reply was read and refused, or the
        // frame never left), nothing can misorder the next command.
        let peer = self.active.as_mut().unwrap();
        peer.control_uncertain = self.pending_confirmation.is_some();
        let replies = peer.output.clone();
        eprintln!("Hot deployment {id} committed but unconfirmed: {reason}; no rollback");
        if manager.serving.read().unwrap().pid.is_some() {
            let line = format!("[Deployment {id}] The new version is listening, but has not confirmed that the sessions were taken over. Check it; do not deploy again.");
            manager.broker.release_all(id, self.deployer.as_deref(), &line, GateDecision::Release).await;
        }
        *slot = self.active.take();
        let Some(native) = self.pending_confirmation else { return };
        // Let observers inspect the uncertain peer. queue rejects it
        // until the outstanding frame has actually been consumed.
        drop(slot);
        let frame = Peer::read_frame(&replies).await;
        // A complete line was consumed (even a refusal or garbage):
        // the stream is back in step. Only EOF/IO errors leave it unknown.
        let consumed = frame.is_ok();
        let late = frame.and_then(|f| f).and_then(Peer::check_ack);
        let mut slot = manager.active.lock().await;
        // The supervisor may already have replaced an exited writer.
        if !slot.as_ref().is_some_and(|peer| Arc::ptr_eq(&peer.output, &replies)) {
            return;
        }
        let peer = slot.take().unwrap();
        let fallback = peer.release != self.destination;
        self.active = Some(peer);
        let refusal = fallback.then_some("candidate refused; previous release resumed");
        let confirmed = async {
            let ack = late?;
            if !native {
                self.publish_serving(ack)?;
                self.release_native_after_go(refusal).await?;
            }
            Phase::Ok(())
        }
        .await;
        match confirmed {
            Ok(()) => {
                self.active.as_mut().unwrap().control_uncertain = false;
                let (status, line) = match refusal {
                    None => (DeployStatus::Switched, "late switch confirmed"),
                    Some(reason) => (DeployStatus::NotSwitched { reason: reason.into() }, reason),
                };
                manager.book.finish(id, status);
                if !native {
                    manager.broker.release_all(id, self.deployer.as_deref(), line, GateDecision::Release).await;
                }
            }
            Err(e) => {
                if consumed {
                    self.active.as_mut().unwrap().control_uncertain = false;
                }
                eprintln!("Late deployment {id} confirmation failed: {e}");
            }
        }
        *slot = self.active.take();
    }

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
        for (name, peer) in
            [("active", &mut self.active), ("candidate", &mut self.candidate), ("replacement", &mut self.replacement)]
        {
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
        self.candidate = Some(Peer::spawn(&self.destination, &self.manager.launch, "standby")?);
        self.candidate.as_mut().unwrap().send(json!({"op":"start"})).await?;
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
            .await
            .map_err(|_| "old fence send deadline")??;
        self.old_known_serving = true;
        self.fence_reply_pending = true;
        let fenced = timeout_at(deadline, old.ack()).await.map_err(|_| "old fence acknowledgement deadline")?;
        self.fence_reply_pending = false;
        let manifest = match fenced {
            Ok(v) => v["manifest"].as_str().ok_or("missing handoff manifest")?.as_bytes().to_vec(),
            Err(reason) => return Err(reason),
        };
        // The new executable must recognize the manifest before the old writer is told to exit.
        let m = std::str::from_utf8(&manifest).map_err(|e| e.to_string())?;
        let candidate = self.candidate.as_mut().unwrap();
        timeout(self.manager.cutover_timeouts.validate, candidate.request(json!({"op":"validate","manifest":m})))
            .await
            .map_err(|_| "candidate validate deadline")??;
        self.manager.serving.write().unwrap().pid = None;
        // After detach may have been sent, neither an abort nor replaying the
        // manifest is safe on timeout. The ack and actual exit share one budget.
        self.old_known_serving = false;
        let deadline = Instant::now() + self.manager.cutover_timeouts.detach;
        let answer = timeout_at(deadline, async {
            old.send(json!({"op":"detach","deploy_id":self.id,"manifest":m})).await?;
            old.read().await
        })
        .await
        .map_err(|_| "old detach acknowledgement deadline")??;
        if answer["ok"] != true && answer["unchanged"] == true {
            // It checked its turns and gave none of them up, so it is still the serving brain.
            self.old_known_serving = true;
            self.manager.serving.write().unwrap().pid = old.process.id();
        }
        Peer::check_ack(answer)?;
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
        let line = format!("[Deployment {}] Not switched: {}. Still running {}.", self.id, reason, self.old_commit);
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
            self.replacement = Some(Peer::spawn(&self.previous_release, &self.manager.launch, "standby")?);
            self.replacement.as_mut().unwrap().send(json!({"op":"start"})).await?;
            self.replacement.as_mut().unwrap().ack().await?;
        }
        let ack = self
            .peer(target)
            .as_mut()
            .unwrap()
            .request(json!({"op":"attach","manifest":std::str::from_utf8(manifest).map_err(|e|e.to_string())?}))
            .await?;
        if ack["phase"] != "ready" {
            return Err("missing pre-GO ready".into());
        }
        Ok(())
    }
    async fn go(&mut self, target: Brain) -> Phase {
        self.peer(target).as_mut().unwrap().send(json!({"op":"go"})).await?;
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
            Some(reason) => format!("[Deployment {id}] Not switched: {reason}. Still running {}.", self.old_commit),
            None => {
                format!("[Deployment {id}] Switched to {}. You can check the version that is running.", peer.commit)
            }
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
            "deployer":self.deployer,"line":line}))
            .await?;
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
        eprintln!(
            "Hot deployment {}: new brain unresponsive after GO; killing it and restoring the previous release",
            self.id
        );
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
        let _ = timeout(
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
