//! One call of a program that the keeper serves itself: a nested shell, or a wait (waits.rs).

use super::*;
use harness_tools::{exec::keeper::KeeperBash, BashOptions};
use harness_types::JobId;
pub(in crate::runtime_bridge) struct KeeperCallback<'a> {
    pub(super) runner: &'a SessionToolRunner,
    pub(super) processes: &'a dyn KeeperProcesses,
    pub(super) cfg: &'a Config,
    pub(super) guest: &'a Guest,
    pub(super) req: &'a Request,
    pub(super) wait: &'a HostWait,
    pub(super) cancel: &'a CancellationToken,
}

impl KeeperCallback<'_> {
    pub(super) fn checkpoint(
        &self,
        host: &SessionRunCodeHost,
        wait: impl FnOnce() -> HostWait,
    ) -> std::result::Result<(), ToolsError> {
        self.runner.checkpoint(self.cfg, self.guest, host, || Boundary::Call(self.req.clone(), Box::new(wait())))
    }

    pub(in crate::runtime_bridge) fn run(
        &self,
        host: &SessionRunCodeHost,
        args: Value,
        inner: &CancelToken,
    ) -> std::result::Result<Value, ToolsError> {
        let a = harness_tools::BashCall::parse(&args)?;
        stopped(self.cancel, self.guest)?;
        let (root, write, background) = {
            let gw = host.gateway.lock().unwrap();
            (gw.workspace_root().to_owned(), gw.write_lock(), gw.jobs().background_owner())
        };
        let _write = write.try_lock().map_err(|_| {
            ToolsError::rejected(
                harness_types::RejectionCode::WorkspaceLocked,
                "workspace write lease is held; cannot execute h.bash",
                json!({"cmd":a.cmd}),
            )
        })?;
        let id = JobId::new(format!("{}:bash:{}", self.cfg.job.record.job_id, self.req.req_id));
        let shell = KeeperBash::start_nested(
            &root,
            &a.cmd,
            id,
            &BashOptions {
                cwd: a.cwd,
                shell: a.shell,
                pipefail: a.pipefail,
                timeout_ms: Some(
                    a.timeout_ms.unwrap_or(self.cfg.timeout_ms).min(self.guest.remaining().as_millis().max(1) as u64),
                ),
                cleanup_timeout: Some(Duration::from_secs(2)),
                ..Default::default()
            },
            &self.cfg.features,
            self.processes,
            inner,
            background,
        )?;
        drop(_write);
        self.run_shell(host, shell, inner)
    }

    pub(super) fn run_shell(
        &self,
        host: &SessionRunCodeHost,
        shell: KeeperBash,
        inner: &CancelToken,
    ) -> std::result::Result<Value, ToolsError> {
        let output = self.collect_shell(host, shell, inner, |shell| HostWait::Bash(shell.clone()))?;
        host.finish_keeper_bash(output, &self.req.name)
    }

    pub(super) fn collect_shell(
        &self,
        host: &SessionRunCodeHost,
        mut shell: KeeperBash,
        inner: &CancelToken,
        save: impl Fn(&KeeperBash) -> HostWait,
    ) -> std::result::Result<harness_tools::BashResult, ToolsError> {
        let mut idle = Pause::default();
        loop {
            self.checkpoint(host, || save(&shell))?;
            let poll = stopped(self.cancel, self.guest)
                .and_then(|_| shell.poll(self.processes, inner).map_err(ToolsError::from));
            match poll {
                Ok((_, Some(outcome))) => return Ok(shell.render(outcome, &self.runner.jobs, &host.store)),
                Ok((false, None)) => std::thread::sleep(idle.next(50)),
                Ok((true, None)) => idle = Pause::default(),
                Err(e) => {
                    shell.stop(self.processes);
                    return Err(e);
                }
            }
        }
    }
}
