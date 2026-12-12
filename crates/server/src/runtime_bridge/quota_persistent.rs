//! Transfer only completed, quota-paused root work. A new native turn consumes
//! an ordinary durable receipt. No in-flight provider request is replayed.
use super::*;
use harness_providers::chatgpt::persistent::MODEL;

const CUE: &str = "【Harness】原任务因额度暂停，旧账号的收尾和等重置提示已失效。已切换订阅账号，在同一会话开启新的 GPT-6.3 Astra 持久（∞）回合；不继承原账号的原生推理或缓存。请核对台账、已完成的工具结果和当前文件，从未完成处继续原任务。不要重放已执行或结果不明的操作。";
const PREFIX: &str = "quota.resume:persistent:";

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Boundary {
    sid: String,
    run: String,
    from: String,
    reset: i64,
}

fn wake_id(b: &Boundary) -> String {
    format!(
        "{PREFIX}{}",
        blake3::hash(json!([b.sid, b.from, b.reset]).to_string().as_bytes()).to_hex()
    )
}

pub(super) fn run_account(registry: &ProviderRegistry, run: &str) -> Option<String> {
    registry
        .chatgpt
        .persistent_account_key(run)
        .map(|key| format!("gpt:{key}"))
}

pub(super) fn target_ready(registry: &ProviderRegistry, payload: &Value) -> bool {
    payload["persistent_handoff"]["to"]
        .as_str()
        .and_then(|to| to.strip_prefix("gpt:"))
        .is_some_and(|key| registry.chatgpt.persistent_target_ready(key))
}

pub(super) fn rejection_key(sid: &str) -> String {
    format!("persistent_quota_rejection:{sid}")
}

// Active-account rotation is global. Never disturb another in-flight native run.
// Only the run that consumed quota.wrap (or a typed rejection) is a source.
// Later background receipts do not replace it. New user work, a stop, an
// uncertain operation, or a changed session choice must stop the handoff.
const READY: &str = "
    SELECT w.session_id,r.id,w.reset_at_ms
    FROM quota_wait w JOIN session s ON s.id=w.session_id
    JOIN run r ON r.session_id=s.id AND r.id=CASE WHEN w.rejected THEN (
        SELECT json_extract(value_json,'$.run') FROM meta WHERE key='persistent_quota_rejection:'||s.id
          AND json_extract(value_json,'$.account')=w.account
          AND json_extract(value_json,'$.reset')=w.reset_at_ms)
      ELSE COALESCE((
        SELECT start.run_id FROM event start INDEXED BY event_stream_type_seq
        JOIN job_notification n ON n.id=substr(json_extract(start.payload_json,'$.input_ids[0]'),6)
        WHERE start.stream_id=s.id AND start.type='run.started'
          AND n.session_id=s.id AND n.kind='quota.wrap' AND n.delivered_at IS NOT NULL
          AND json_extract(n.payload,'$.quota_account')=w.account
          AND json_extract(n.payload,'$.reset_at_ms')=w.reset_at_ms ORDER BY start.seq DESC LIMIT 1),(
        SELECT f.run_id FROM event f INDEXED BY event_stream_type_seq
        JOIN quota_notice n ON n.session_id=s.id AND n.account=w.account AND n.window='five_hour'
        JOIN event warning ON warning.stream_id=s.id AND warning.type='provider.warning'
          AND json_extract(warning.payload_json,'$.wrap_run')=f.run_id
          AND json_extract(warning.payload_json,'$.reset_at_ms')=w.reset_at_ms
        WHERE f.stream_id=s.id AND f.type='run.finished' AND json_extract(f.payload_json,'$.reason')='quota_paused'
          AND n.reset_at_ms=w.reset_at_ms ORDER BY f.seq DESC LIMIT 1)) END
    JOIN event e ON e.run_id=r.id AND e.stream_id=s.id AND e.type='run.finished'
    JOIN event first ON first.run_id=r.id AND first.stream_id=s.id AND first.type='run.started'
    JOIN checkpoint c ON c.id=s.active_checkpoint_id AND c.session_id=s.id
    WHERE w.account=?1 AND w.provider_id='chatgpt' AND w.model_id=?2 AND w.reset_at_ms>?3
      AND (?5 IS NULL OR w.session_id=?5)
      AND s.state='idle' AND s.parent_session_id IS NULL AND s.backend_id=w.provider_id
      AND s.model_id=w.model_id AND s.current_thinking='persistent'
      AND r.backend_id=w.provider_id AND r.model_id=w.model_id AND r.thinking_level='persistent'
      AND r.epoch_no=s.epoch_no AND r.ended_at_ms IS NOT NULL
      AND r.state=CASE WHEN w.rejected THEN 'failed' ELSE 'succeeded' END
      AND EXISTS (SELECT 1 FROM event cp WHERE cp.stream_id=s.id AND cp.type='checkpoint.sealed'
                  AND cp.run_id=r.id AND cp.seq<=c.through_seq)
      AND NOT EXISTS (SELECT 1 FROM json_each(e.payload_json,'$.pending_input_ids') p
        WHERE NOT EXISTS (SELECT 1 FROM job_notification n WHERE n.id=substr(p.value,6)
             AND n.session_id=s.id AND (n.kind LIKE 'job.%' OR n.kind='daemon')))
      AND NOT EXISTS (SELECT 1 FROM event later WHERE later.stream_id=s.id AND later.seq>first.seq
        AND (later.type='input.uncertain'
          OR (later.type='input.enqueued' AND COALESCE(json_extract(later.payload_json,'$.role'),'user')!='system_notification')
          OR (later.type='run.started' AND NOT EXISTS (
              SELECT 1 FROM job_notification n WHERE n.id=substr(json_extract(later.payload_json,'$.input_ids[0]'),6)
                AND n.session_id=s.id AND (n.kind LIKE 'job.%' OR n.kind='daemon')))
          OR (later.type='run.finished' AND later.seq>e.seq AND json_extract(later.payload_json,'$.status')!='succeeded')))
      AND NOT EXISTS (SELECT 1 FROM run busy WHERE busy.backend_id='chatgpt' AND busy.thinking_level='persistent'
                      AND busy.state IN ('starting','running','gated','stopping'))
      AND NOT EXISTS (SELECT 1 FROM meta WHERE key='job_wake_paused:'||s.id)
      AND NOT EXISTS (SELECT 1 FROM job_notification n WHERE n.session_id=s.id AND n.kind='quota.resume'
                      AND (?4 IS NULL OR n.id!=?4)
                      AND (n.delivered_at IS NULL OR json_extract(n.payload,'$.team_retry_account')=w.account))
    ORDER BY e.gseq LIMIT 1";

fn boundary(
    db: &rusqlite::Connection,
    from: &str,
    now: i64,
    admission: Option<(&str, &str)>,
) -> std::result::Result<Option<Boundary>, harness_store::StoreError> {
    use rusqlite::OptionalExtension;
    if !db.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            READY,
            (
                from,
                MODEL,
                now,
                admission.map(|a| a.0),
                admission.map(|a| a.1),
            ),
            |r| {
                Ok(Boundary {
                    sid: r.get(0)?,
                    run: r.get(1)?,
                    from: from.to_owned(),
                    reset: r.get(2)?,
                })
            },
        )
        .optional()?)
}

fn blocked_targets(
    db: &rusqlite::Connection,
    now: i64,
) -> std::result::Result<BTreeSet<String>, harness_store::StoreError> {
    // Do not bounce back to an exhausted source before its reset, even if
    // a dashboard snapshot still shows headroom after an explicit rejection.
    let mut q = db.prepare(
        "SELECT account FROM quota_wait WHERE provider_id='chatgpt' AND reset_at_ms>?1
        UNION SELECT json_extract(payload,'$.persistent_handoff.from') FROM job_notification
        WHERE id GLOB 'quota.resume:persistent:*' AND json_extract(payload,'$.reset_at_ms')>?1",
    )?;
    let rows = q.query_map([now], |r| r.get::<_, String>(0))?;
    let mut blocked = BTreeSet::new();
    for row in rows {
        if let Some(key) = row?.strip_prefix("gpt:") {
            blocked.insert(key.to_owned());
        }
    }
    Ok(blocked)
}

impl RuntimeService {
    pub(super) fn persistent_boundary(&self, now: i64) -> Result<Option<Boundary>> {
        let Some(from) = gpt_account(&self.registry) else {
            return Ok(None);
        };
        let pending = self.store.read_with(|db| boundary(db, &from, now, None))?;
        Ok(pending.filter(|b| run_account(&self.registry, &b.run).is_none_or(|key| key == b.from)))
    }

    pub(super) async fn try_persistent_handoff(&self, b: Boundary) -> Result<()> {
        let config: String = self
            .store
            .read_with(|c| Ok(c.query_row(SETTINGS, [], |r| r.get(0))?))?;
        let config: Settings = serde_json::from_str(&config)?;
        if !config.enabled || !self.registry.chatgpt.can_rotate_to_another_account() {
            return Ok(());
        }
        let Some(source) = b.from.strip_prefix("gpt:") else {
            return Ok(());
        };
        let blocked = self
            .store
            .read_with(|db| blocked_targets(db, auth::now_ms()))?;
        // Uses the existing throttled metadata sampler only, never a model probe.
        self.registry.chatgpt.request_usage();
        let Some(reservation) = self
            .registry
            .chatgpt
            .reserve_persistent_handoff(source, config.threshold_percent, &blocked)
            .await
        else {
            return Ok(());
        };
        let target = reservation.target_key().to_owned();
        let registry = self.registry.clone();
        self.commit_persistent_handoff(b, target, move || {
            registry
                .chatgpt
                .activate_persistent_handoff(reservation)
                .unwrap_or(false)
        })?;
        Ok(())
    }

    pub(super) fn commit_persistent_handoff(
        &self,
        b: Boundary,
        target: String,
        activate: impl FnOnce() -> bool + Send + 'static,
    ) -> Result<bool> {
        let Ok(_gate) = self.update_gate.try_lock() else {
            return Ok(false);
        };
        if self.hot_drain.load(Ordering::Acquire)
            || self.rewinding.lock().unwrap().contains(&b.sid)
            || self
                .pending_submissions
                .lock()
                .unwrap()
                .contains_key(&b.sid)
            || self.persistent_boundary(auth::now_ms())?.as_ref() != Some(&b)
        {
            return Ok(false);
        }
        let now = auth::now_ms();
        let id = wake_id(&b);
        let to = format!("gpt:{target}");
        let payload =
            json!({"job_id":id, "job_kind":"quota.resume", "status":"ready","summary":CUE,
            "quota_account":to, "provider_id":"chatgpt", "model_id":MODEL, "reset_at_ms":b.reset,
            "persistent_handoff":{"from":b.from,"to":to,"source_run":b.run}})
            .to_string();
        let receipt = id.clone();
        let reserved = self.store.write_with(move |tx, _| {
            if boundary(tx, &b.from, now, None)?.as_ref() != Some(&b)
                || blocked_targets(tx, now)?.contains(&target)
            {
                return Ok(false);
            }
            harness_store::enqueue_job_notification_in_tx(
                tx,
                &id,
                &b.sid,
                "quota.resume",
                &payload,
                now,
            )
        })?;
        if !reserved {
            return Ok(false);
        }
        // The receipt is committed *before* the local account CAS. If either
        // persistence step fails, no source wait has been consumed. Admission
        // requires the selected account, so a crash cannot send on the old one.
        if activate() {
            return Ok(true);
        }
        self.store.write_with(move |tx, _| {
            tx.execute(
                "DELETE FROM job_notification WHERE id=?1 AND delivered_at IS NULL
                AND NOT EXISTS(SELECT 1 FROM event WHERE event_id='evt_jnotif_'||?1)",
                [&receipt],
            )?;
            Ok(())
        })?;
        Ok(false)
    }
}

// Consume the original wait only with durable input admission. Re-delivery after
// restart reuses the same receipt and event IDs. Never override a changed model.
pub(in crate::runtime_bridge) fn admit(
    tx: &rusqlite::Transaction<'_>,
    sid: &str,
    payload: &Value,
) -> std::result::Result<bool, harness_store::StoreError> {
    let p = &payload["persistent_handoff"];
    let Some(from) = p["from"].as_str() else {
        return Ok(false);
    };
    let Some(reset) = payload["reset_at_ms"].as_i64() else {
        return Ok(false);
    };
    let Some(run) = p["source_run"].as_str() else {
        return Ok(false);
    };
    let Some(id) = payload["id"].as_str() else {
        return Ok(false);
    };
    // A crash between card commit and dispatch may leave that event visible.
    // Reuse it only while the same route is still selected and no later work
    // has started; a previously started run is never automatically replayed.
    if let Some(seq) = tx.query_row(
        "SELECT (SELECT seq FROM event WHERE stream_id=?1 AND event_id=?2)",
        (sid, format!("evt_jnotif_{id}")),
        |r| r.get::<_, Option<i64>>(0),
    )? {
        return Ok(tx.query_row("SELECT EXISTS(SELECT 1 FROM session WHERE id=?1 AND state='idle'
            AND parent_session_id IS NULL AND backend_id='chatgpt' AND model_id=?2 AND current_thinking='persistent'
            AND NOT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND seq>?3
                AND type IN ('input.enqueued','run.started','input.uncertain')))", (sid,MODEL,seq), |r| r.get(0))?);
    }
    if !boundary(tx, from, auth::now_ms(), Some((id, sid)))?
        .is_some_and(|b| b.run == run && b.reset == reset && wake_id(&b) == id)
    {
        return Ok(false);
    }
    Ok(tx.execute(
        "DELETE FROM quota_wait WHERE session_id=?1 AND account=?2 AND reset_at_ms=?3",
        (sid, from, reset),
    )? == 1)
}

pub(super) fn expire_reservation(
    store: &Store,
    target: &Target,
    reset: i64,
    now: i64,
) -> Result<()> {
    let id = wake_id(&Boundary {
        sid: target.sid.clone(),
        run: String::new(),
        from: target.account.clone(),
        reset,
    });
    store.write_with(move |tx, _| {
        tx.execute(
            "UPDATE job_notification SET delivered_at=?2 WHERE id=?1 AND delivered_at IS NULL
            AND NOT EXISTS(SELECT 1 FROM event WHERE event_id='evt_jnotif_'||?1)",
            (&id, now),
        )?;
        Ok(())
    })?;
    Ok(())
}
