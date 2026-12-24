//! Links from events to the blobs they name. A linked blob is kept as long as its event.

use rusqlite::{params, Transaction};
use serde_json::Value;

use crate::{CachedSql, StoreError};

pub fn link_event_blob_in_tx(
    tx: &Transaction<'_>,
    event_id: &str,
    blob_hash: &str,
    purpose: &str,
) -> Result<(), StoreError> {
    let event_id = event_id.trim();
    let blob_hash = blob_hash.trim();
    let purpose = purpose.trim();
    if event_id.is_empty() || blob_hash.is_empty() || purpose.is_empty() {
        return Ok(());
    }
    tx.execute_cached(
        "INSERT OR IGNORE INTO event_blob (event_id, blob_hash, purpose)
         SELECT ?1, hash, ?3 FROM blob WHERE hash = ?2",
        params![event_id, blob_hash, purpose],
    )?;
    Ok(())
}

pub fn link_event_blobs_in_tx(tx: &Transaction<'_>, event_id: &str, payload: &Value) -> Result<(), StoreError> {
    if let Some(arr) = payload.get("output_refs").and_then(Value::as_array) {
        for item in arr {
            if let Some(hash) = item.get("blake3").and_then(Value::as_str) {
                let purpose = if item.get("media_type").and_then(Value::as_str) == Some("application/json") {
                    "output_meta"
                } else {
                    "output"
                };
                link_event_blob_in_tx(tx, event_id, hash, purpose)?;
            } else if let Some(hash) = item.as_str() {
                link_event_blob_in_tx(tx, event_id, hash, "output")?;
            }
        }
    }
    if let Some(out_ref) = payload.get("output_ref") {
        if let Some(hash) = out_ref.get("blake3").and_then(Value::as_str).or_else(|| out_ref.as_str()) {
            link_event_blob_in_tx(tx, event_id, hash, "output")?;
        }
    }
    if let Some(meta_ref) = payload.get("output_meta_ref") {
        if let Some(hash) = meta_ref.get("blake3").and_then(Value::as_str).or_else(|| meta_ref.as_str()) {
            link_event_blob_in_tx(tx, event_id, hash, "output_meta")?;
        }
    }
    if let Some(out_str) = payload.get("output").and_then(Value::as_str) {
        if out_str.trim_start().starts_with('{') {
            if let Ok(inner) = serde_json::from_str::<Value>(out_str) {
                if let Some(out_ref) = inner.get("output_ref") {
                    if let Some(hash) = out_ref.get("blake3").and_then(Value::as_str).or_else(|| out_ref.as_str()) {
                        link_event_blob_in_tx(tx, event_id, hash, "output")?;
                    }
                }
                if let Some(meta_ref) = inner.get("output_meta_ref") {
                    if let Some(hash) = meta_ref.get("blake3").and_then(Value::as_str).or_else(|| meta_ref.as_str()) {
                        link_event_blob_in_tx(tx, event_id, hash, "output_meta")?;
                    }
                }
            }
        }
    }
    Ok(())
}
