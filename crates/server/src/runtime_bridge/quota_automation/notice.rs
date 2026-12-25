//! The notice of a window that is nearly used up: its texts, its receipt and the record of it.

use super::*;

pub(super) const CHILD_WRAP: &str = "请立即收尾：只快速完成当前这一步；没做完的改动先提交，不适合提交就记进账本，写清改到哪里。然后结束本回合并提交最终报告，写清已完成并验证的结果、未完成事项和下一步。不要开始新工作。额度重置后主会话会被唤醒，再续用你继续。";

impl Period {
    pub(super) fn notice(self) -> &'static str {
        match self {
            Self::Week => "quota.handoff",
            Self::FiveHour => "quota.wrap",
        }
    }

    pub(super) fn instructions(self) -> &'static str {
        match self {
            Self::Week => "请现在更新台账或交接文档；若没有，请在工作目录新建 HANDOFF.md。写清目标和授权范围、已完成并验证的结果、当前状态、下一步、关键文件和验证命令，确保新会话无需上下文也能接手。写完告诉用户文档路径，再继续手头工作，并在阶段结束时更新文档。",
            Self::FiveHour => "请只快速完成当前这一步，保存进度并更新台账（若没有，请写一份交接说明，记下已验证结果、未完成事项和下一步）。不要开始新任务或再派子代理。请停在可恢复的检查点，等额度重置后再继续。运行中的子代理会同时收到收尾通知；重置后你会被唤醒，届时再续用它们。",
        }
    }
}

pub(super) fn notification(target: &Target, kind: &str, reset: i64, summary: &str) -> (String, String) {
    let id =
        format!("{kind}:{}", blake3::hash(json!([target.sid, target.account, reset]).to_string().as_bytes()).to_hex());
    let payload = json!({"job_id":id,"job_kind":kind,"status":"ready","summary":summary,
        "quota_account":target.account,"provider_id":target.provider,"model_id":target.model,"reset_at_ms":reset});
    (id, payload.to_string())
}

pub(super) fn notice_kind(payload: &Value) -> Option<&str> {
    payload["kind"].as_str().or_else(|| payload["job_kind"].as_str())
}

/// A `provider.warning` about a window that is nearly used up.
pub(super) fn warning_payload(code: &str, provider: &str, account: &str, window: Window, message: &str) -> Value {
    json!({
        "code": code, "provider_id": provider, "quota_bucket_id": usage_bucket(account), "message": message,
        "window": window.period.id(), "used_percent": window.used, "reset_at_ms": window.reset,
    })
}

pub(super) fn record_notice(
    dispatcher: &Dispatcher,
    target: &Target,
    window: Window,
    now: i64,
    warn_only: bool,
) -> Result<()> {
    record_notice_with_switch(dispatcher, target, window, now, warn_only, false)
}

pub(super) fn record_notice_with_switch(
    dispatcher: &Dispatcher,
    target: &Target,
    window: Window,
    now: i64,
    warn_only: bool,
    switch: bool,
) -> Result<()> {
    let Window { period, used, reset } = window;
    let banner = format!(
        "订阅额度提醒：{}已用 {used:.1}%，已安排{}。",
        period.label(),
        if warn_only {
            "当前有备用账号，不暂停任务"
        } else if switch {
            "收尾当前一步后切换账号并继续"
        } else if period == Period::FiveHour {
            "收尾，重置后将自动唤醒"
        } else {
            "写交接文档"
        }
    );
    let minutes = reset.saturating_sub(now).saturating_add(59_999) / 60_000;
    let summary = if switch {
        persistent::SWITCH_NOTICE.to_owned()
    } else {
        format!(
            "【Harness 额度自动通知】{}已用 {used:.1}%，约 {minutes} 分钟后重置。{}",
            period.label(),
            period.instructions()
        )
    };
    let (id, payload) =
        notification(target, if warn_only { "quota.pool_warning" } else { period.notice() }, reset, &summary);
    let warning = warning_payload("QUOTA_HIGH", &target.provider, &target.account, window, &banner).to_string();
    let target = target.clone();
    dispatcher.commit(|store| {
        Ok(store.write_with(move |tx, _| {
            if !tx.query_row(ENABLED, [], |r| r.get::<_, bool>(0))? {
                return Ok(());
            }
            // A still-high reading must not replace an earlier recovery that has come due.
            if !warn_only
                && period == Period::FiveHour
                && tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM quota_wait
            WHERE session_id=?1 AND account=?2 AND reset_at_ms<=?3) OR EXISTS(SELECT 1 FROM job_notification
            WHERE session_id=?1 AND kind='quota.resume' AND delivered_at IS NULL
            AND json_extract(payload,'$.quota_account')=?2)",
                    (&target.sid, &target.account, now),
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Ok(());
            }
            if warn_only {
                // A pool warning is not a pause receipt. In particular it must not be
                // counted as a paused child or suppress a later genuine wrap.
                let inserted = tx.execute(
                    "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
                SELECT ?1,id,last_seq+1,'provider.warning',1,?3,?4 FROM stream WHERE id=?2
                ON CONFLICT(event_id) DO NOTHING",
                    (format!("evt_{id}"), &target.sid, now, &warning),
                )?;
                if inserted != 0 {
                    tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [&target.sid])?;
                }
                return Ok(());
            }
            // Never use a changed reset timestamp to re-notify before the prior period expires.
            let fresh = tx.execute(
                "INSERT INTO quota_notice(session_id,account,window,reset_at_ms)
             SELECT ?1,?2,?3,?4 WHERE EXISTS(SELECT 1 FROM session WHERE id=?1 AND state IN ('idle','running'))
             ON CONFLICT(session_id,account,window) DO UPDATE SET reset_at_ms=excluded.reset_at_ms
             WHERE quota_notice.reset_at_ms<=?5",
                (&target.sid, &target.account, period.id(), reset, now),
            )?;
            if fresh == 0 {
                return Ok(());
            }
            let seq: i64 = tx.query_row(
                "UPDATE stream SET last_seq=last_seq+1 WHERE id=?1 RETURNING last_seq",
                [&target.sid],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
            VALUES (?1,?2,?3,'provider.warning',1,?4,?5)",
                (format!("evt_{id}"), &target.sid, seq, now, &warning),
            )?;
            harness_store::enqueue_job_notification_in_tx(tx, &id, &target.sid, period.notice(), &payload, now)?;
            if period == Period::FiveHour {
                tx.execute(WAIT, (&target.sid, &target.account, &target.provider, &target.model, reset, false))?;
            }
            Ok(())
        })?)
    })
}
