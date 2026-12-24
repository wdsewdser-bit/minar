//! Commands of a client run once: a repeated command gets the stored result of the first run.

use harness_types::{CommandId, DeviceId, EventId, OperationId, RunId, StreamId};
use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cached_sql::CachedSql;
use crate::event_links::link_event_blobs_in_tx;
use crate::writer::Store;
use crate::StoreError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdempotentCommand {
    pub device_id: DeviceId,
    pub command_id: CommandId,
    pub method: String,
    pub params_hash: String,
    pub expected_seq: Option<u64>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome<T> {
    pub replayed: bool,
    pub accepted_gseq: u64,
    pub result: T,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppendEventRequest {
    pub event_id: EventId,
    pub stream_id: StreamId,
    pub event_type: String,
    pub event_version: u32,
    pub at_ms: i64,
    pub operation_id: Option<OperationId>,
    pub run_id: Option<RunId>,
    pub payload_json: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendEventResult {
    pub event_id: EventId,
    pub stream_id: StreamId,
    pub seq: u64,
    pub gseq: u64,
}

impl Store {
    pub fn append_event_idempotent(
        &self,
        cmd: IdempotentCommand,
        req: AppendEventRequest,
    ) -> Result<CommandOutcome<AppendEventResult>, StoreError> {
        let payload_str = serde_json::to_string(&req.payload_json)?;
        self.write_with_config(move |tx, _, _| {
            if let Some(replayed) = check_command_dedupe::<AppendEventResult>(tx, &cmd)? {
                return Ok(replayed);
            }

            let current_seq: Option<i64> = tx
                .query_row_cached("SELECT last_seq FROM stream WHERE id = ?1", params![req.stream_id.as_str()], |row| {
                    row.get(0)
                })
                .optional()?;

            let Some(current_seq_i64) = current_seq else {
                return Err(StoreError::NotFound { entity: "stream", id: req.stream_id.to_string() });
            };
            let current_seq = current_seq_i64 as u64;

            if let Some(expected_seq) = cmd.expected_seq {
                if current_seq != expected_seq {
                    return Err(StoreError::RevisionConflict {
                        stream_id: req.stream_id.to_string(),
                        expected_seq,
                        actual_seq: current_seq,
                    });
                }
            }

            let next_seq = current_seq + 1;
            tx.execute_cached(
                "UPDATE stream SET last_seq = ?1 WHERE id = ?2",
                params![next_seq as i64, req.stream_id.as_str()],
            )?;
            tx.execute_cached(
                "INSERT INTO event (
                    event_id, stream_id, seq, type, event_version, at_ms,
                    operation_id, run_id, payload_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    req.event_id.as_str(),
                    req.stream_id.as_str(),
                    next_seq as i64,
                    req.event_type,
                    req.event_version as i64,
                    req.at_ms,
                    req.operation_id.as_ref().map(|v| v.as_str()),
                    req.run_id.as_ref().map(|v| v.as_str()),
                    payload_str,
                ],
            )?;
            let gseq = tx.last_insert_rowid() as u64;
            link_event_blobs_in_tx(tx, req.event_id.as_str(), &req.payload_json)?;

            let result = AppendEventResult {
                event_id: req.event_id.clone(),
                stream_id: req.stream_id.clone(),
                seq: next_seq,
                gseq,
            };
            record_command_dedupe(tx, &cmd, gseq, &result)?;

            Ok(CommandOutcome { replayed: false, accepted_gseq: gseq, result })
        })
    }
}

pub(crate) fn check_command_dedupe<T: for<'de> Deserialize<'de>>(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
) -> Result<Option<CommandOutcome<T>>, StoreError> {
    let existing: Option<(String, String, String, i64)> = tx
        .query_row_cached(
            "SELECT method, params_hash, accepted_result_json, accepted_gseq
             FROM command_dedupe
             WHERE device_id = ?1 AND command_id = ?2",
            params![cmd.device_id.as_str(), cmd.command_id.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let Some((method, params_hash, accepted_result_json, accepted_gseq)) = existing else {
        return Ok(None);
    };

    if method != cmd.method || params_hash != cmd.params_hash {
        return Err(StoreError::CommandConflict {
            device_id: cmd.device_id.to_string(),
            command_id: cmd.command_id.to_string(),
        });
    }

    let result: T = serde_json::from_str(&accepted_result_json)?;
    Ok(Some(CommandOutcome { replayed: true, accepted_gseq: accepted_gseq as u64, result }))
}

pub(crate) fn record_command_dedupe<T: Serialize>(
    tx: &Transaction<'_>,
    cmd: &IdempotentCommand,
    accepted_gseq: u64,
    result: &T,
) -> Result<(), StoreError> {
    let result_json = serde_json::to_string(result)?;
    tx.execute_cached(
        "INSERT INTO command_dedupe (
            device_id, command_id, method, params_hash, accepted_result_json, accepted_gseq, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            cmd.device_id.as_str(),
            cmd.command_id.as_str(),
            cmd.method,
            cmd.params_hash,
            result_json,
            accepted_gseq as i64,
            cmd.created_at_ms,
        ],
    )?;
    Ok(())
}
