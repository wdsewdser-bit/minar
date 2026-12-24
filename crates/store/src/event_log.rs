//! The one place that appends to the `event` table.
//!
//! An append takes the next sequence number of its stream and writes the row in the caller's
//! transaction, so an event and the rows it describes commit together.

use crate::{link_event_blobs_in_tx, metering, part_compaction, StoreError};
use rusqlite::{OptionalExtension, Transaction};
use serde_json::Value;

#[derive(Clone, Copy, Debug)]
pub struct NewEvent<'a> {
    pub event_id: &'a str,
    pub stream_id: &'a str,
    pub kind: &'a str,
    pub at_ms: i64,
    pub operation_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub payload: &'a Value,
}

/// Position of a written event: `seq` counts within its stream, `gseq` over all streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppendedEvent {
    pub seq: u64,
    pub gseq: u64,
}

/// Appends the row only.
pub fn append_in_tx(tx: &Transaction<'_>, event: &NewEvent<'_>) -> Result<AppendedEvent, StoreError> {
    let seq: i64 = tx
        .prepare_cached("UPDATE stream SET last_seq = last_seq + 1 WHERE id = ?1 RETURNING last_seq")?
        .query_row([event.stream_id], |row| row.get(0))
        .optional()?
        .ok_or_else(|| StoreError::NotFound { entity: "stream", id: event.stream_id.to_owned() })?;
    tx.prepare_cached(
        "INSERT INTO event(event_id, stream_id, seq, type, event_version, at_ms, operation_id, run_id, payload_json)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8)",
    )?
    .execute((
        event.event_id,
        event.stream_id,
        seq,
        event.kind,
        event.at_ms,
        event.operation_id,
        event.run_id,
        serde_json::to_string(event.payload)?,
    ))?;
    Ok(AppendedEvent { seq: seq as u64, gseq: tx.last_insert_rowid() as u64 })
}

/// Appends the row and updates everything derived from it: links to output blobs, the mark that a
/// streamed part waits for compaction, and the usage tables.
pub fn append_projected_in_tx(tx: &Transaction<'_>, event: &NewEvent<'_>) -> Result<AppendedEvent, StoreError> {
    let appended = append_in_tx(tx, event)?;
    link_event_blobs_in_tx(tx, event.event_id, event.payload)?;
    if let ("message.part", Some(run_id)) = (event.kind, event.run_id) {
        part_compaction::mark_pending(tx, event.stream_id, run_id)?;
    }
    metering::project_event_in_tx(tx, event.stream_id, event.kind, event.run_id, event.payload, event.at_ms)?;
    Ok(appended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use serde_json::json;

    fn event<'a>(event_id: &'a str, stream_id: &'a str, payload: &'a Value) -> NewEvent<'a> {
        NewEvent { event_id, stream_id, kind: "test.event", at_ms: 5, operation_id: None, run_id: Some("run"), payload }
    }

    fn database() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE stream(id TEXT PRIMARY KEY, last_seq INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE event(gseq INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT UNIQUE, stream_id TEXT, seq INTEGER,
                type TEXT, event_version INTEGER, at_ms INTEGER, operation_id TEXT, run_id TEXT, payload_json TEXT);
             INSERT INTO stream(id) VALUES ('a'), ('b');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn every_stream_counts_for_itself_and_gseq_counts_over_all() {
        let mut conn = database();
        let tx = conn.transaction().unwrap();
        let payload = json!({"text": "hello"});
        let positions = [("1", "a"), ("2", "b"), ("3", "a")]
            .map(|(id, stream)| append_in_tx(&tx, &event(id, stream, &payload)).unwrap())
            .map(|position| (position.seq, position.gseq));
        assert_eq!(positions, [(1, 1), (1, 2), (2, 3)]);
        let row: (String, i64, String) = tx
            .query_row("SELECT type, event_version, payload_json FROM event WHERE event_id = '3'", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        assert_eq!(row, ("test.event".to_owned(), 1, payload.to_string()));
    }

    #[test]
    fn an_unknown_stream_is_refused() {
        let mut conn = database();
        let tx = conn.transaction().unwrap();
        let error = append_in_tx(&tx, &event("1", "missing", &json!({}))).unwrap_err();
        assert!(matches!(error, StoreError::NotFound { entity: "stream", .. }), "{error}");
    }
}
