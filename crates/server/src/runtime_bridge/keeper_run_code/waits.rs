//! Long host waits have their own continuation: preserve the original approval
//! and child selection, never resend a permission request or consume a result twice.
use super::*;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Approval {
    id: String,
    session_id: String,
    action: String,
    background_child: Option<String>,
    expires_at_ms: i64,
    seq: u64,
    decision: Option<PermissionDecisionKind>,
}

impl Approval {
    fn capture(manager: &PermissionManager, id: &str) -> Self {
        let entries = manager.entries.lock().unwrap();
        let e = &entries[id];
        Self {
            id: id.to_owned(),
            session_id: e.session_id.clone(),
            action: e.action.clone(),
            background_child: e.background_child.clone(),
            expires_at_ms: e.expires_at_ms,
            seq: e.seq,
            decision: e.resolved_decision.clone(),
        }
    }

    pub(super) fn cancel(&self, manager: &PermissionManager) {
        manager.resolve_cancelled(&self.id);
    }

    pub(super) fn refresh(&mut self, manager: &PermissionManager) {
        *self = Self::capture(manager, &self.id);
    }

    pub(super) fn restore(&self, manager: &PermissionManager, call: &CallId) {
        manager.entries.lock().unwrap().insert(
            self.id.clone(),
            PendingPermission {
                session_id: self.session_id.clone(),
                call_id: call.to_string(),
                background_child: self.background_child.clone(),
                action: self.action.clone(),
                expires_at_ms: self.expires_at_ms,
                seq: self.seq,
                resolved_decision: self.decision.clone(),
                waiter: None,
            },
        );
    }
}

impl KeeperCallback<'_> {
    // A directory walk or large line scan can outlive pre-drain. Stop only
    // this read, not the job. No partial result has been observed yet; if it
    // races to success we keep that result and park the unsent reply instead.
    pub(in crate::runtime_bridge) fn scan<T>(
        &self,
        host: &SessionRunCodeHost,
        parent: &CancelToken,
        read: impl Fn(CancelToken) -> std::result::Result<T, ToolsError>,
    ) -> std::result::Result<T, ToolsError> {
        let id = &self.cfg.job.record.job_id;
        let states = &self.runner.keeper_run_code.states;
        loop {
            stopped(self.cancel, self.guest)?;
            let token = CancelToken::new();
            let linked = token.clone();
            let _hook = RpcCancelHookGuard {
                cancel: Some(parent.clone()),
                hook_id: parent.register_abort_hook(move || linked.cancel()),
            };
            {
                let mut programs = states.lock().unwrap();
                if !matches!(programs.get(id), Some(Program::Running)) {
                    drop(programs);
                    self.checkpoint(host, || HostWait::BeforeCall)?;
                    continue;
                }
                programs.insert(id.clone(), Program::Reading(token.clone()));
            }
            let result = read(token.clone());
            let mut programs = states.lock().unwrap();
            if matches!(programs.get(id), Some(Program::Reading(_))) {
                programs.insert(id.clone(), Program::Running);
            }
            if !matches!(result, Err(ToolsError::Cancelled(_)))
                || !token.is_cancelled()
                || parent.is_cancelled()
            {
                return result;
            }
        }
    }

    pub(in crate::runtime_bridge) fn already_launched(&self) -> bool {
        matches!(
            (self.req.name.as_str(), self.wait),
            (
                "daemon_start" | "h.daemon_start",
                HostWait::DaemonReady { .. }
            ) | (
                "verify_targets" | "h.verify_targets",
                HostWait::Verify { .. }
            )
        )
    }

    pub(in crate::runtime_bridge) fn daemon_start(
        &self,
        host: &SessionRunCodeHost,
        mut args: Value,
        cancel: Option<CancelToken>,
    ) -> std::result::Result<Value, ToolsError> {
        let execute = |args, cancel| {
            let start = host
                .gateway
                .lock()
                .unwrap()
                .independent_call(&self.req.name, args, cancel);
            start()
        };
        let (Some(ms), Some(port), Some(id)) = (
            args["ready_timeout_ms"].as_u64(),
            args["port"].as_u64().and_then(|p| u16::try_from(p).ok()),
            args["id"].as_str().map(str::to_owned),
        ) else {
            return execute(args, cancel);
        };
        let (mut reply, deadline_ms) = match self.wait {
            HostWait::DaemonReady { reply, deadline_ms } => (reply.clone(), *deadline_ms),
            _ => {
                args.as_object_mut().unwrap().remove("ready_timeout_ms");
                let reply = execute(args, cancel)?;
                (
                    reply,
                    now_ms().saturating_add(ms.min(i64::MAX as u64) as i64),
                )
            }
        };
        let left = Duration::from_millis(deadline_ms.saturating_sub(now_ms()).max(0) as u64);
        let ready = ToolGateway::keeper_daemon_ready(&host.gateway, &id, port, left, || {
            self.checkpoint(host, || HostWait::DaemonReady {
                reply: reply.clone(),
                deadline_ms,
            })?;
            stopped(self.cancel, self.guest)
        })?;
        reply["ready"] = json!(ready);
        Ok(reply)
    }

    pub(in crate::runtime_bridge) fn verify(
        &self,
        host: &SessionRunCodeHost,
        args: &Value,
        inner: &CancelToken,
    ) -> std::result::Result<harness_tools::targeted_verify::VerifyTargetsResult, ToolsError> {
        let saved = match self.wait {
            HostWait::Verify { check, .. } => Some(check),
            _ => None,
        };
        ToolGateway::verify_targets_keeper(
            &host.gateway,
            args,
            inner.clone(),
            saved,
            |check, command| {
                let shell = match (command, self.wait) {
                    (None, HostWait::Verify { shell, .. }) => {
                        if let Some(ready) = &self.cfg.lease_ready {
                            ready.notify_one();
                        }
                        shell.clone()
                    }
                    (Some((cmd, mut opts)), _) => {
                        stopped(self.cancel, self.guest)?;
                        let left = self.guest.remaining().as_millis().max(1) as u64;
                        opts.timeout_ms = Some(opts.timeout_ms.unwrap_or(left).min(left));
                        KeeperBash::start_nested(
                            &self.runner.workspace_root,
                            &cmd,
                            JobId::new(format!(
                                "{}:verify:{}",
                                self.cfg.job.record.job_id, self.req.req_id
                            )),
                            &opts,
                            &self.cfg.features,
                            self.processes,
                            inner,
                            None,
                        )?
                    }
                    _ => unreachable!("resume requires a saved verifier"),
                };
                self.collect_shell(host, shell, inner, |shell| HostWait::Verify {
                    check: check.clone(),
                    shell: shell.clone(),
                })
            },
        )
    }

    pub(in crate::runtime_bridge) fn resuming_approval(&self, action: &str) -> bool {
        matches!(self.wait, HostWait::Approval(a) if a.action == action)
    }

    // Called only on the blocking RPC driver, never on an async runtime worker.
    async fn parkable<T>(
        &self,
        host: &SessionRunCodeHost,
        future: impl std::future::Future<Output = T>,
        save: impl Fn() -> HostWait,
    ) -> std::result::Result<T, ToolsError> {
        tokio::pin!(future);
        loop {
            tokio::select! {
                biased;
                result = &mut future => return Ok(result),
                _ = tokio::time::sleep(Duration::from_millis(50)) => self.checkpoint(host, &save)?,
            }
        }
    }

    pub(in crate::runtime_bridge) async fn permission(
        &self,
        host: &SessionRunCodeHost,
        action: &str,
        resources: Value,
        preview: Value,
        cancel: &CancellationToken,
        extra: Option<&CancellationToken>,
    ) -> std::result::Result<PermissionDecisionKind, ToolsError> {
        let manager = &host.permissions;
        let (id, rx, deadline) = match self.wait {
            HostWait::Approval(a) if a.action == action => {
                let (tx, rx) = oneshot::channel();
                let mut entries = manager.entries.lock().unwrap();
                let entry = entries.get_mut(&a.id).expect("restored approval");
                if let Some(decision) = &entry.resolved_decision {
                    return Ok(decision.clone());
                }
                entry.waiter = Some(tx);
                let left = a
                    .expires_at_ms
                    .saturating_sub(manager.clock.now_ms())
                    .max(0) as u64;
                (
                    a.id.clone(),
                    rx,
                    harness_runtime::clock_util::now(manager.clock.as_ref())
                        + Duration::from_millis(left),
                )
            }
            _ => manager
                .request_permission_details(
                    &host.permission_session,
                    &host.call_id,
                    action,
                    resources,
                    preview,
                )
                .map_err(|e| ToolsError::PermissionDenied(e.to_string()))?,
        };
        self.parkable(
            host,
            manager.await_decision(&id, rx, deadline, cancel, extra),
            || HostWait::Approval(Approval::capture(manager, &id)),
        )
        .await?
        .map_err(|_| ToolsError::Cancelled("run_code permission cancelled".into()))
    }

    pub(in crate::runtime_bridge) fn child_selection(&self) -> Option<(Vec<Value>, u64)> {
        match self.wait {
            HostWait::Children {
                selected,
                deadline_ms,
            } => Some((
                selected.clone(),
                deadline_ms.saturating_sub(now_ms()).max(0) as u64,
            )),
            _ => None,
        }
    }

    pub(in crate::runtime_bridge) async fn wait_children(
        &self,
        host: &SessionRunCodeHost,
        selected: &[Value],
        remaining: Duration,
        future: impl std::future::Future<Output = ()>,
    ) -> std::result::Result<(), String> {
        let deadline_ms =
            now_ms().saturating_add(remaining.as_millis().min(i64::MAX as u128) as i64);
        self.parkable(host, future, || HostWait::Children {
            selected: selected.to_vec(),
            deadline_ms,
        })
        .await
        .map_err(|e| e.to_string())
    }
}
