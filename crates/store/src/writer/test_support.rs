//! Rows that the tests of other crates need, but that production code writes elsewhere: messages
//! are stored by the turn commit in harness-runtime, devices by the pairing code in
//! harness-server-core.

use harness_types::{BlobRef, DeviceId, DeviceScope, EventId, MessageId, RunId, SessionId};
use rusqlite::{params, OptionalExtension};

use super::Store;
use crate::blobs::{commit_staged_blob_in_tx, stage_blob_outside_tx};
use crate::StoreError;

#[derive(Clone, Debug)]
pub struct RecordMessageRequest {
    pub message_id: MessageId,
    pub session_id: SessionId,
    pub run_id: Option<RunId>,
    pub role: String,
    pub body_bytes: Vec<u8>,
    pub media_type: String,
    pub skeletal_summary: String,
    /// Not stored: it only fed the message search table, which is no longer written.
    pub rationale_text: String,
    pub is_pinned: bool,
    pub complete: bool,
    pub at_ms: i64,
    pub event_id: EventId,
}

#[derive(Clone, Debug)]
pub struct RecordMessageResult {
    pub message_id: MessageId,
    pub seq: u64,
    pub gseq: u64,
    pub body_ref: BlobRef,
}

impl Store {
    pub fn register_device(
        &self,
        device_id: DeviceId,
        label: impl Into<String>,
        client_kind: impl Into<String>,
        token_hash: impl Into<String>,
        scopes: &[DeviceScope],
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let label = label.into();
        let client_kind = client_kind.into();
        let token_hash = token_hash.into();
        if device_id.as_str().trim().is_empty()
            || label.trim().is_empty()
            || client_kind.trim().is_empty()
            || token_hash.trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "device_id, label, client_kind, and token_hash must not be empty".to_owned(),
            ));
        }
        let scopes_json = serde_json::to_string(scopes)?;
        self.write_with_config(move |tx, _, _| {
            tx.execute(
                "INSERT INTO device (id, label, client_kind, token_hash, scopes_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   label = excluded.label,
                   client_kind = excluded.client_kind,
                   token_hash = excluded.token_hash,
                   scopes_json = excluded.scopes_json,
                   auth_revision = device.auth_revision + 1",
                params![device_id.as_str(), label, client_kind, token_hash, scopes_json, created_at_ms],
            )?;
            Ok(())
        })
    }

    pub fn record_message(&self, req: RecordMessageRequest) -> Result<RecordMessageResult, StoreError> {
        if req.message_id.as_str().trim().is_empty()
            || req.session_id.as_str().trim().is_empty()
            || req.event_id.as_str().trim().is_empty()
        {
            return Err(StoreError::InvalidArgument(
                "message_id, session_id, and event_id must not be empty".to_owned(),
            ));
        }
        if !matches!(req.role.as_str(), "user" | "assistant" | "tool" | "system_squash") {
            return Err(StoreError::InvalidArgument(format!("invalid message role: {}", req.role)));
        }

        self.ensure_writable()?;
        let staged_body = stage_blob_outside_tx(
            &self.inner.config.root_dir,
            &req.body_bytes,
            &req.media_type,
            self.inner.config.disk_budget(),
        )?;
        let RecordMessageRequest {
            message_id,
            session_id,
            run_id,
            role,
            skeletal_summary,
            is_pinned,
            complete,
            at_ms,
            event_id,
            ..
        } = req;

        self.write_with_config(move |tx, cfg, created| {
            let current_seq: i64 = tx
                .query_row("SELECT last_seq FROM stream WHERE id = ?1", params![session_id.as_str()], |row| row.get(0))
                .optional()?
                .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.to_string() })?;

            let body_ref = commit_staged_blob_in_tx(tx, &cfg.root_dir, staged_body, at_ms, created)?;

            let next_seq = current_seq + 1;
            tx.execute("UPDATE stream SET last_seq = ?1 WHERE id = ?2", params![next_seq, session_id.as_str()])?;

            tx.execute(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms, run_id, payload_json
                 ) VALUES (?1, ?2, ?3, 'message.finalized', 1, ?4, ?5, ?6)",
                params![
                    event_id.as_str(),
                    session_id.as_str(),
                    next_seq,
                    at_ms,
                    run_id.as_ref().map(|v| v.as_str()),
                    "{}"
                ],
            )?;
            let gseq = tx.last_insert_rowid() as u64;

            tx.execute(
                "INSERT INTO message (
                    id, session_id, run_id, role, finalized_seq, body_hash,
                    skeletal_summary, is_pinned, complete, source_event_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    message_id.as_str(),
                    session_id.as_str(),
                    run_id.as_ref().map(|v| v.as_str()),
                    role,
                    next_seq,
                    body_ref.blake3,
                    skeletal_summary,
                    i64::from(is_pinned),
                    i64::from(complete),
                    event_id.as_str(),
                ],
            )?;

            Ok(RecordMessageResult { message_id, seq: next_seq as u64, gseq, body_ref })
        })
    }
}
