//! Persistent job completion notification queue (job_notification table).

use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::{Store, StoreError};

/// 持久化后台作业通知记录 / Persistent background job notification row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobNotificationRecord {
    pub id: String,
    pub session_id: String,
    pub kind: String,
    pub payload: String,
    pub created_at: i64,
    #[serde(default)]
    pub delivered_at: Option<i64>,
}

/// 在给定写事务内幂等写入通知（按主键 id 去重）/ Enqueue notification in tx, deduplicated by id.
pub fn enqueue_job_notification_in_tx(
    tx: &Transaction<'_>,
    id: &str,
    session_id: &str,
    kind: &str,
    payload: &str,
    created_at: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "INSERT INTO job_notification (id, session_id, kind, payload, created_at, delivered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)
         ON CONFLICT(id) DO NOTHING",
        params![id, session_id, kind, payload, created_at],
    )?;
    Ok(changed > 0)
}

/// 在给定写事务内原子标记通知已送达 / Mark notification delivered atomically within tx.
pub fn mark_job_notification_delivered_in_tx(
    tx: &Transaction<'_>,
    id: &str,
    delivered_at: i64,
) -> Result<bool, StoreError> {
    let changed = tx.execute(
        "UPDATE job_notification
         SET delivered_at = ?1
         WHERE id = ?2 AND delivered_at IS NULL",
        params![delivered_at, id],
    )?;
    Ok(changed > 0)
}

/// Prevent replay of notifications from turns removed by a committed context rewind.
pub fn withdraw_reverted_job_notifications(tx: &Transaction<'_>, sid: &str, cutoff: u64, at: i64) -> Result<(), StoreError> {
    tx.execute("UPDATE job SET spec_json=json_set(spec_json,'$.rollback_cancel',json('true')) WHERE session_id=?1 AND parent_run_id IN
        (SELECT run_id FROM event WHERE stream_id=?1 AND type='run.started' AND seq>?2)", params![sid,cutoff])?;
    tx.execute("UPDATE job_notification SET delivered_at=?3,payload=json_set(payload,'$.withdrawn',json('true')) WHERE session_id=?1 AND delivered_at IS NULL AND kind='job.bridge' AND
        json_extract(payload,'$.origin_run_id') IN (SELECT run_id FROM event WHERE stream_id=?1 AND type='run.started' AND seq>?2)", params![sid,cutoff,at])?;
    Ok(())
}

impl Store {
    /// 写入待送达作业通知，若 id 已存在则返回 false（去重）。
    /// Persist a pending job notification; returns false if id already exists.
    pub fn enqueue_job_notification(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        payload: &str,
        created_at: i64,
    ) -> Result<bool, StoreError> {
        let id = id.to_owned();
        let session_id = session_id.to_owned();
        let kind = kind.to_owned();
        let payload = payload.to_owned();
        self.write_with(move |tx, _| {
            enqueue_job_notification_in_tx(tx, &id, &session_id, &kind, &payload, created_at)
        })
    }

    /// 列出尚未送达的通知（按 created_at 升序）。
    /// List undelivered job notifications ordered by creation timestamp.
    pub fn list_undelivered_job_notifications(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<JobNotificationRecord>, StoreError> {
        let sid = session_id.map(str::to_owned);
        self.read_with(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, kind, payload, created_at, delivered_at
                 FROM job_notification
                 WHERE delivered_at IS NULL AND (?1 IS NULL OR session_id = ?1)
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let rows = stmt.query_map([&sid], |row| {
                Ok(JobNotificationRecord {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    kind: row.get(2)?,
                    payload: row.get(3)?,
                    created_at: row.get(4)?,
                    delivered_at: row.get(5)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(StoreError::from)
        })
    }

    /// 按主键查询单条通知记录 / Fetch a single job notification record by id.
    pub fn get_job_notification(
        &self,
        id: &str,
    ) -> Result<Option<JobNotificationRecord>, StoreError> {
        let id = id.to_owned();
        self.read_with(move |conn| {
            conn.query_row(
                "SELECT id, session_id, kind, payload, created_at, delivered_at
                 FROM job_notification
                 WHERE id = ?1",
                [&id],
                |row| {
                    Ok(JobNotificationRecord {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        kind: row.get(2)?,
                        payload: row.get(3)?,
                        created_at: row.get(4)?,
                        delivered_at: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
        })
    }

}
