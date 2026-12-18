//! Transfer only completed, quota-paused root work. A new native turn consumes
//! an ordinary durable receipt. No in-flight provider request is replayed.
use super::*;
use harness_providers::chatgpt::persistent::MODEL;

const CUE: &str = "【Harness】原任务因额度暂停，旧账号的收尾和等重置提示已失效。已切换订阅账号，在同一会话开启新的 GPT-6.3 Astra 持久（∞）回合；不继承原账号的原生推理或缓存。请核对台账、已完成的工具结果和当前文件，从未完成处继续原任务。不要重放已执行或结果不明的操作。";
pub(super) const SWITCH_NOTICE: &str = "你的额度即将用尽，请收尾当前一步。接下来会自动切换账号并继续。";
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
// SQLite otherwise starts with SCAN first USING INDEX event_run even when
// quota_wait is empty. Keep the small candidate set ahead of both event lookups.
const READY: &str = "
    SELECT w.session_id,r.id,w.reset_at_ms
    FROM quota_wait w CROSS JOIN session s ON s.id=w.session_id
    CROSS JOIN run r ON r.session_id=s.id AND r.id=CASE WHEN w.rejected THEN (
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
    CROSS JOIN event e INDEXED BY event_run_finished ON e.run_id=r.id AND e.stream_id=s.id AND e.type='run.finished'
    CROSS JOIN event first INDEXED BY event_run ON first.run_id=r.id AND first.stream_id=s.id AND first.type='run.started'
    JOIN checkpoint c ON c.id=s.active_checkpoint_id AND c.session_id=s.id
    WHERE w.account=?1 AND w.provider_id='chatgpt' AND w.model_id=?2 AND w.reset_at_ms>?3
      AND (?5 IS NULL OR w.session_id=?5)
      AND s.state='idle' AND s.parent_session_id IS NULL AND s.backend_id=w.provider_id
      AND s.model_id=w.model_id AND s.current_thinking='persistent'
      AND r.backend_id=w.provider_id AND r.model_id=w.model_id AND r.thinking_level='persistent'
      AND r.ended_at_ms IS NOT NULL AND c.epoch_no=s.epoch_no
      AND (r.epoch_no=s.epoch_no OR (r.epoch_no<s.epoch_no
          AND EXISTS (SELECT 1 FROM event h WHERE h.stream_id=s.id AND h.seq>e.seq
              AND h.seq<=c.through_seq AND h.type='context.activated'
              AND json_extract(h.payload_json,'$.reason')='skeletal_handoff')))
      AND NOT EXISTS (SELECT 1 FROM event h WHERE h.stream_id=s.id AND h.seq>first.seq
          AND h.type='context.activated'
          AND COALESCE(json_extract(h.payload_json,'$.reason'),'')<>'skeletal_handoff')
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
      AND NOT EXISTS (SELECT 1 FROM meta WHERE key='job_wake_paused:'||s.id AND value_json<>json_quote('quota'))
      AND NOT EXISTS (SELECT 1 FROM job_notification n WHERE n.session_id=s.id AND n.kind='quota.resume'
                      AND (?4 IS NULL OR n.id!=?4)
                      AND ((n.delivered_at IS NULL AND NOT EXISTS (
                              SELECT 1 FROM event used INDEXED BY event_stream_type_seq
                              WHERE used.stream_id=s.id AND used.type='run.started'
                                AND EXISTS (SELECT 1 FROM json_each(used.payload_json,'$.input_ids')
                                            WHERE value='jinp_'||n.id)))
                           OR json_extract(n.payload,'$.team_retry_account')=w.account))
    ORDER BY e.gseq LIMIT 1";

#[cfg(test)]
#[harness_fixture_test::test]
async fn persistent_quota_boundary_does_not_scan_event_history() {
    let f = crate::runtime_bridge::w11_review_tests::Fixture::new();
    let plan = f.service.store.read_with(|db| {
        let mut stmt = db.prepare(&format!("EXPLAIN QUERY PLAN {READY}"))?;
        let rows = stmt.query_map(("gpt:test", MODEL, 0_i64, None::<&str>, None::<&str>),
            |row| row.get::<_, String>(3))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }).unwrap();
    for alias in ["e", "first"] {
        assert!(plan.iter().any(|step| step.starts_with(&format!("SEARCH {alias} "))), "{plan:#?}");
    }
    f.shutdown().await;
}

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

    /// Verify a backup's quota and native catalog before promising a switch.
    /// This is metadata only; the actual idle handoff independently rechecks it.
    pub(super) async fn preview_persistent_handoff(&self, now: i64) -> Result<Option<String>> {
        let config: String = self.store.read_with(|db| Ok(db.query_row(SETTINGS, [], |r| r.get(0))?))?;
        let config: Settings = serde_json::from_str(&config)?;
        if !config.enabled || !self.registry.chatgpt.can_rotate_to_another_account() {
            return Ok(None);
        }
        let Some(from) = gpt_account(&self.registry) else { return Ok(None); };
        let Some(source) = from.strip_prefix("gpt:") else { return Ok(None); };
        let credits_back = config.credits_fallback && self.registry.chatgpt.credits_switch_back_ready();
        if !credits_back && !cached_windows(&self.registry, &from, now).iter().any(|window|
            window.period == Period::FiveHour && window.used >= f64::from(config.threshold_percent)) {
            return Ok(None);
        }
        let pending = self.store.read_with(|db| {
            let mut q = db.prepare("SELECT r.id FROM run r JOIN session s ON s.id=r.session_id
                WHERE s.parent_session_id IS NULL AND r.backend_id='chatgpt' AND r.model_id=?1
                  AND r.thinking_level='persistent' AND r.state IN ('starting','running','gated','stopping')
                  AND NOT EXISTS (SELECT 1 FROM quota_notice n WHERE n.session_id=s.id
                    AND n.account=?2 AND n.window='five_hour' AND n.reset_at_ms>?3)")?;
            let rows = q.query_map((MODEL, &from, now), |r| r.get::<_,String>(0))?;
            Ok(rows.collect::<std::result::Result<Vec<_>,_>>()?)
        })?;
        if !pending.iter().any(|run| run_account(&self.registry, run).as_deref() == Some(&from)) {
            return Ok(None);
        }
        let blocked = self.store.read_with(|db| blocked_targets(db, now))?;
        let ready = self.registry.chatgpt.reserve_persistent_handoff(source, config.threshold_percent, &blocked)
            .await.is_some();
        Ok(ready.then_some(from))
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
        // Account quota and catalog metadata only; never a model probe.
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
