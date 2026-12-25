//! The run a session is in: its cancel token, its background jobs, and the results the provider has not read yet.

use super::*;

/// How long a stop waits for background jobs to end.
const JOB_STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

impl BridgeMcpServer {
    pub(crate) fn set_bridge_turn(
        &self,
        session: &str,
        run: String,
        parent: &CancellationToken,
        native: CancellationToken,
        input_control: Option<Arc<harness_runtime::TurnInputControl>>,
    ) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session) {
            let mut index = self.inner.token_index.lock().expect("token_index");
            if let Some(old) = reg.scoped_token.take() {
                index.remove(&old);
            }
            reg.completed = Default::default();
            reg.hot_calls = Default::default();
            reg.turn_cancel = Arc::new(Mutex::new(native));
            reg.turn_jobs = Some(Arc::new(
                jobs::TurnJobs::new(run, parent)
                    .with_input_control(input_control)
                    .with_keeper_bash(reg.keeper_bash_enabled),
            ));
            reg.window = None;
            reg.api_window = None;
        }
    }

    pub(crate) fn bind_bridge_turn(
        &self,
        session: &str,
        run: String,
        parent: &CancellationToken,
        native: CancellationToken,
        scope: Option<(String, Arc<harness_runtime::TurnInputControl>)>,
    ) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session) {
            let mut index = self.inner.token_index.lock().expect("token_index");
            if let Some(old) = reg.scoped_token.take() {
                index.remove(&old);
            }
            if let Some((token, _)) = &scope {
                index.insert(token.clone(), session.to_owned());
                reg.scoped_token = Some(token.clone());
            }
            reg.completed = Default::default();
            reg.hot_calls = Default::default();
            reg.turn_cancel = Arc::new(Mutex::new(native));
            reg.turn_jobs = Some(Arc::new(
                jobs::TurnJobs::new(run, parent)
                    .with_input_control(scope.map(|(_, control)| control))
                    .with_keeper_bash(reg.keeper_bash_enabled),
            ));
            reg.window = None;
            reg.api_window = None;
        }
    }

    /// 更新当前活跃回合的 `tool_cancel`（使 tools 在 Steer 宽限期内不提前被取消）。
    pub fn set_turn_cancel(&self, session_id: &str, cancel: CancellationToken) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session_id) {
            reg.completed = Default::default();
            reg.hot_calls = Default::default();
            reg.turn_jobs = None;
            if let Some(token) = reg.scoped_token.take() {
                self.inner.token_index.lock().expect("token_index").remove(&token);
            }
            reg.window = None;
            reg.api_window = None;
            reg.turn_cancel = Arc::new(Mutex::new(cancel));
        }
    }

    /// Keep tools/list available to an in-process keeper, but retire the run itself.
    pub(crate) fn retire_subagent_turn(&self, session: &str) {
        let mut sessions = self.inner.sessions.lock().expect("mcp_sessions");
        if let Some(reg) = sessions.get_mut(session).filter(|reg| reg.is_subagent) {
            hot::retire_finished(&reg.hot_calls);
            reg.turn_cancel.lock().expect("turn_cancel").cancel();
            reg.window = None;
            reg.api_window = None;
            reg.turn_jobs = None;
        }
    }

    #[cfg(test)]
    pub(crate) fn record_completed_for_test(&self, sid: &str, id: CallId, name: String, result: ToolExecResult) {
        self.inner.sessions.lock().unwrap().get(sid).unwrap().completed.lock().unwrap().push((id, name, result));
    }

    pub fn take_completed(&self, session_id: &str) -> Vec<(CallId, String, ToolExecResult)> {
        self.inner
            .sessions
            .lock()
            .expect("mcp_sessions")
            .get(session_id)
            .map(|r| {
                // The SDK step has retired: its adapter can no longer need a finished wire reply.
                hot::retire_finished(&r.hot_calls);
                std::mem::take(&mut *r.completed.lock().expect("completed tools"))
            })
            .unwrap_or_default()
    }

    pub(crate) fn set_tool_activity(&self, session: &str, activity: ToolActivity) {
        if let Some(reg) = self.inner.sessions.lock().expect("mcp_sessions").get_mut(session) {
            reg.activity = activity;
        }
    }

    pub(crate) fn tool_activity(&self, session: &str) -> ToolActivity {
        self.inner
            .sessions
            .lock()
            .expect("mcp_sessions")
            .get(session)
            .map(|reg| reg.activity.clone())
            .unwrap_or_default()
    }

    pub(crate) fn supports_native_jobs(&self, session: &str) -> bool {
        // Subagent registrations do not own native actor turns or their job notifications.
        self.inner.sessions.lock().expect("mcp_sessions").get(session).is_some_and(|reg| {
            !reg.disable_subagent && reg.tool_runner.bridge_job_registry().is_some_and(|jobs| jobs.has_durable_owner())
        })
    }

    fn jobs_of(&self, session: &str) -> Option<harness_tools::JobRegistry> {
        let sessions = self.inner.sessions.lock().expect("mcp_sessions");
        sessions.get(session)?.tool_runner.bridge_job_registry()
    }

    pub(crate) fn wake_jobs(&self, session: &str) {
        if let Some(jobs) = self.jobs_of(session) {
            jobs.wake_notifications();
        }
    }

    pub(crate) fn has_background_jobs(&self, session: &str) -> bool {
        self.jobs_of(session).is_some_and(|jobs| !jobs.bridge_jobs_after(None).is_empty())
    }

    /// Stops the background jobs of a session, or only those of some runs, and waits for their end. Returns whether
    /// there were any. A job may ignore the stop, so the wait has a limit.
    pub(crate) async fn cancel_background(
        &self,
        session: &str,
        origins: Option<&std::collections::HashSet<String>>,
    ) -> crate::Result<bool> {
        let Some(jobs) = self.jobs_of(session) else { return Ok(false) };
        let ids = jobs.bridge_jobs_after(origins);
        let mut updates = jobs.subscribe();
        for id in &ids {
            jobs.cancel(id);
        }
        let running = || ids.iter().filter(|id| !jobs.is_settled(id)).count();
        let settled = async {
            while running() > 0 {
                let _ = updates.changed().await;
            }
        };
        if tokio::time::timeout(JOB_STOP_LIMIT, settled).await.is_err() {
            eprintln!("job cancellation deadline of session {session}: {} still running", running());
            return Err(crate::Error::rpc(-32006, "JOB_STOP_TIMEOUT"));
        }
        Ok(!ids.is_empty())
    }
}
