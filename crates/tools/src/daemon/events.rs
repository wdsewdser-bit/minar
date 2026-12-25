//! What the session hears about its daemons: a change for the page, and a notice for the model when one has ended.

use super::*;

impl DaemonManagerShared {
    pub(super) fn emit_daemon_changed(&self, status: &DaemonStatus) {
        let Some(store) = &self.store else {
            return;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return;
        };

        let ev = PersistentEvent::DaemonChanged {
            workspace_id: ctx.workspace_id,
            daemon_id: status.daemon_id.clone(),
            state: status.state,
            pid: status.pid,
            port: status.port,
            cmd: status.cmd.clone(),
        };
        let about = format!("daemon-{}", status.daemon_id.as_str());
        let payload = session_events::data(&ev);
        session_events::append(store, &ctx.session_id, ctx.device_id.as_ref(), "daemon.changed", &about, payload);
    }

    fn enqueue_completion_notification(&self, status: &DaemonStatus, notif_id: &str) -> bool {
        let now_ms = status.stopped_at_ms.unwrap_or_else(now_ms);
        let Some(store) = &self.store else {
            return false;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return false;
        };
        let status_str = match status.state {
            DaemonState::Stopped => "succeeded",
            DaemonState::Failed => "failed",
            DaemonState::Running => "running",
        };
        let summary = format!(
            "Background process {} ended, status: {}{}.",
            status.daemon_id.as_str(),
            status_str,
            status.exit_code.map(|c| format!(", exit code {c}")).unwrap_or_default()
        );
        let payload = JobNotificationPayload {
            version: 1,
            job_id: status.daemon_id.as_str().to_owned(),
            job_kind: "daemon".to_owned(),
            status: status_str.to_owned(),
            command: Some(status.cmd.clone()),
            exit_code: status.exit_code,
            summary: Some(summary),
            error: (status.state == DaemonState::Failed).then(|| match status.exit_code {
                Some(code) => format!("daemon '{}' exited with code {code}", status.daemon_id.as_str()),
                None => status.warnings.last().cloned().unwrap_or_else(|| "the daemon is lost".to_owned()),
            }),
            daemon_id: Some(status.daemon_id.as_str().to_owned()),
            port: status.port,
            output_refs: None,
        };
        let mut payload = json!(payload);
        payload["origin_started_at_ms"] = json!(status.started_at_ms);
        let payload_json = payload.to_string();
        match store.enqueue_job_notification(notif_id, ctx.session_id.as_str(), "daemon", &payload_json, now_ms) {
            Ok(inserted) => inserted,
            Err(error) => {
                eprintln!("could not persist completion {notif_id}: {error}");
                false
            }
        }
    }

    pub(super) fn complete_daemon(&self, status: &DaemonStatus, notification_id: &str) {
        let notify = self.enqueue_completion_notification(status, notification_id);
        self.emit_daemon_changed(status);
        if notify {
            if let Some(wake) = &*self.wake_notify.lock().unwrap_or_else(|e| e.into_inner()) {
                wake.notify_one();
            }
        }
    }
}
