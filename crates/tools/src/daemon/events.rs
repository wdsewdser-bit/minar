//! What the session hears about its daemons: a change for the page, and a notice for the model when one has ended.

use super::*;

static DAEMON_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

impl DaemonManagerShared {
    pub(super) fn emit_daemon_changed(&self, status: &DaemonStatus) {
        let Some(store) = &self.store else {
            return;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return;
        };

        let seq = DAEMON_EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let Ok(device_id) = crate::journal::audit_device(store, ctx.device_id.as_ref(), &ctx.session_id, now_ms) else {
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
        let payload_json = match serde_json::to_value(&ev) {
            Ok(mut v) => v.as_object_mut().and_then(|obj| obj.remove("data")).unwrap_or(Value::Null),
            Err(_) => json!({
                "daemon_id": status.daemon_id,
                "state": status.state,
                "cmd": status.cmd,
            }),
        };
        let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
        let _ = store.append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new(crate::journal::persistent_id(&format!(
                    "cmd-daemon-{}-{seq}",
                    status.daemon_id.as_str()
                ))),
                method: "daemon.changed".to_owned(),
                params_hash,
                expected_seq: None,
                created_at_ms: now_ms,
            },
            AppendEventRequest {
                event_id: EventId::new(crate::journal::persistent_id(&format!(
                    "ev-daemon-{}-{seq}",
                    status.daemon_id.as_str()
                ))),
                stream_id: StreamId::new(ctx.session_id.as_str()),
                event_type: "daemon.changed".to_owned(),
                event_version: 1,
                at_ms: now_ms,
                operation_id: None,
                run_id: None,
                payload_json,
            },
        );
    }

    fn enqueue_completion_notification(&self, status: &DaemonStatus, notif_id: &str) -> bool {
        let now_ms = status.stopped_at_ms.unwrap_or_else(now_unix_ms);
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
            "后台守护命令 {} 已结束，状态：{}{}。",
            status.daemon_id.as_str(),
            status_str,
            status.exit_code.map(|c| format!("，退出码 {c}")).unwrap_or_default()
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
