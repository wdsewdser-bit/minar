//! What the session hears about a job: a change for the page, and a notice for the model when it has ended.

use super::*;

static JOB_SEQ: AtomicU64 = AtomicU64::new(1);

impl JobRegistry {
    pub(super) fn emit_job_changed(&self, record: &JobRecord, output_refs: Vec<BlobRef>, error: Option<Value>) {
        self.emit_job_changed_inner(record, output_refs, error, None, false, None, None);
    }

    pub(super) fn emit_job_changed_inner(
        &self,
        record: &JobRecord,
        output_refs: Vec<BlobRef>,
        error: Option<Value>,
        origin_run: Option<&str>,
        detached: bool,
        output: Option<&str>,
        call_id: Option<&CallId>,
    ) {
        let Some(store) = &self.store else {
            return;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return;
        };

        let seq = JOB_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ms = now_unix_ms();
        let Ok(device_id) = crate::journal::audit_device(store, ctx.device_id.as_ref(), &ctx.session_id, now_ms) else {
            return;
        };

        let ev = PersistentEvent::JobChanged {
            job_id: record.job_id.clone(),
            kind: record.kind.as_str().to_owned(),
            state: record.state.as_str().to_owned(),
            session_id: Some(ctx.session_id.clone()),
            // A detached job names the tool call it came from, so the UI shows it as running in
            // the background instead of interrupted.
            call_id: call_id.filter(|_| detached).cloned(),
            preset: None,
            tier: None,
            model_id: None,
            output_refs,
            error,
        };
        let mut payload_json = match serde_json::to_value(&ev) {
            Ok(mut v) => v.as_object_mut().and_then(|obj| obj.remove("data")).unwrap_or(Value::Null),
            Err(_) => json!({
                "job_id": record.job_id,
                "kind": record.kind.as_str(),
                "state": record.state.as_str(),
                "output_refs": [],
            }),
        };
        if let Some(run) = origin_run {
            payload_json["origin_run_id"] = json!(run);
            payload_json["background"] = json!(detached);
            payload_json["command_summary"] = json!(record.command);
            payload_json["started_at_ms"] = json!(record.created_at_ms);
            payload_json["exit_code"] = json!(record.exit_code);
            if detached {
                payload_json["output_summary"] = json!(output.map(|text| text.chars().take(600).collect::<String>()));
            }
        }
        let (params_hash, _) = compute_blake3(payload_json.to_string().as_bytes());
        let _ = store.append_event_idempotent(
            IdempotentCommand {
                device_id,
                command_id: CommandId::new(crate::journal::persistent_id(&format!(
                    "cmd-job-{}-{seq}",
                    record.job_id.as_str()
                ))),
                method: "job.changed".to_owned(),
                params_hash,
                expected_seq: None,
                created_at_ms: now_ms,
            },
            AppendEventRequest {
                event_id: EventId::new(crate::journal::persistent_id(&format!(
                    "ev-job-{}-{seq}",
                    record.job_id.as_str()
                ))),
                stream_id: StreamId::new(ctx.session_id.as_str()),
                event_type: "job.changed".to_owned(),
                event_version: 1,
                at_ms: now_ms,
                operation_id: None,
                run_id: None,
                payload_json,
            },
        );
    }

    // Returns (terminal result committed, pending notification inserted).
    pub(super) fn finish_bridge_job(
        &self,
        record: &JobRecord,
        run: &str,
        refs: &[BlobRef],
        output: Option<&str>,
        changes: usize,
    ) -> (bool, bool) {
        let (Some(store), Some(ctx)) = (&self.store, self.session_ctx.lock().unwrap().clone()) else {
            return (false, false);
        };
        let summary: String = output.unwrap_or_default().chars().take(600).collect();
        let payload = json!({"version":1,"job_id":record.job_id,"job_kind":record.kind.as_str(),"status":record.state.as_str(),
            "command":record.command,"exit_code":record.exit_code,"summary":summary,"output_refs":refs,
            "origin_run_id":run,"origin_started_at_ms":record.created_at_ms,"applied_file_changes":changes});
        let record_json = json!(record).to_string();
        let id = record.job_id.to_string();
        let sid = ctx.session_id.to_string();
        let state = if record.state == JobState::TimedOut { "failed" } else { record.state.as_str() };
        let now = now_unix_ms();
        match store.write_with(move |tx, _| {
            let data = payload.to_string();
            if tx.execute("UPDATE job SET state=?2,result_json=json_set(?3,'$.attribution','pending','$.job',json(?5)),updated_at_ms=?4 WHERE id=?1 AND state='running'", (&id, state, &data, now, &record_json))? == 0 { return Ok((false, false)); }
            // Only a committed context removal can set this marker.
            let reverted: bool = tx.query_row("SELECT COALESCE(json_extract(spec_json,'$.rollback_cancel'),0) FROM job WHERE id=?1", [&id], |r| r.get(0))?;
            if reverted { return Ok((true, false)); }
            let notified = harness_store::enqueue_job_notification_in_tx(tx, &format!("notif-job-{id}"), &sid, "job.bridge", &data, now)?;
            Ok((true, notified))
        }) {
            Ok(outcome) => outcome,
            Err(error) => { eprintln!("bridge job completion could not be persisted: {error}"); (false, false) }
        }
    }

    pub(super) fn enqueue_completion_notification(
        &self,
        record: &JobRecord,
        output_refs: &[BlobRef],
        error: Option<&Value>,
    ) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let ctx = self.session_ctx.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(ctx) = ctx else {
            return false;
        };
        let notif_id = format!("notif-job-{}", record.job_id.as_str());
        let kind = format!("job.{}", record.kind.as_str());
        let err_str = error.map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()));
        let summary = format!(
            "后台作业 {} ({}) 已结束，状态：{}{}。",
            record.job_id.as_str(),
            record.kind.as_str(),
            record.state.as_str(),
            record.exit_code.map(|c| format!("，退出码 {c}")).unwrap_or_default()
        );
        let payload = JobNotificationPayload {
            version: 1,
            job_id: record.job_id.as_str().to_owned(),
            job_kind: record.kind.as_str().to_owned(),
            status: record.state.as_str().to_owned(),
            command: Some(record.command.clone()),
            exit_code: record.exit_code,
            summary: Some(summary),
            error: err_str,
            daemon_id: None,
            port: None,
            output_refs: if output_refs.is_empty() { None } else { Some(output_refs.to_vec()) },
        };
        let mut payload = json!(payload);
        payload["origin_started_at_ms"] = json!(record.created_at_ms);
        let payload_json = payload.to_string();
        match store.enqueue_job_notification(
            &notif_id,
            ctx.session_id.as_str(),
            &kind,
            &payload_json,
            record.updated_at_ms,
        ) {
            Ok(inserted) => inserted,
            Err(error) => {
                eprintln!("could not persist completion {notif_id}: {error}");
                false
            }
        }
    }
}
