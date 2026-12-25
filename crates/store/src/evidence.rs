//! Evidence: long tool output that the model reads page by page, through a handle or by position.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::clock;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use self::window::{verify_evidence_file, EvidencePage, EvidenceWindow};
use crate::blobs::{get_blob_meta_with_conn, get_blob_with_conn, is_bare_blake3_hex};
use crate::cached_sql::CachedSql;
use crate::writer::Store;
use crate::{meta, StoreError};

mod window;

pub const MAX_EVIDENCE_SLICE_BYTES: usize = 8192;
pub const DEFAULT_MAX_HANDLE_READ_BYTES: usize = 32 * 1024;
/// Source of handles for over-cap run_code output; paging it back is exempt from read quotas.
pub const RUN_CODE_OUTPUT_SOURCE: &str = "run_code_output";
/// Archived model report, also safe to read back in full via bounded pages.
pub const SUBAGENT_REPORT_SOURCE: &str = "subagent_report";
pub const DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES: usize = 64 * 1024;

static HANDLE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceAnchor {
    #[default]
    Head,
    Tail,
}

impl EvidenceAnchor {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Tail => "tail",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceHandleMeta {
    pub captured_bytes: usize,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_lossy: bool,
    pub stderr_lossy: bool,
    pub streams_merged_not_interleaved: bool,
    pub source_tool: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceSliceRequest<'a> {
    pub session_id: &'a str,
    pub handle: &'a str,
    pub anchor: EvidenceAnchor,
    pub offset: usize,
    pub limit: Option<usize>,
    pub caller: &'a str,
    pub max_handle_bytes: Option<usize>,
    pub max_session_bytes: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSlice {
    #[serde(rename = "ref")]
    pub blob_ref: String,
    pub offset: usize,
    pub len: usize,
    pub total_len: usize,
    pub text: String,
    pub eof: bool,
    pub truncated: bool,
    pub content_type: String,
    pub clipped: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandleEvidenceSlice {
    pub handle: String,
    pub anchor: String,
    pub slice_start: usize,
    pub slice_end: usize,
    pub next_offset: usize,
    pub has_more: bool,
    pub captured_bytes: usize,
    pub text: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_lossy: bool,
    pub stderr_lossy: bool,
    pub streams_merged_not_interleaved: bool,
    pub content_type: String,
    pub clipped: bool,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

fn issue_evidence_handle_in_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    blob_hash: &str,
    meta: &EvidenceHandleMeta,
) -> Result<String, StoreError> {
    let session_id = session_id.trim();
    let blob_hash = blob_hash.trim();
    if session_id.is_empty() || blob_hash.is_empty() {
        return Err(StoreError::InvalidArgument(
            "INVALID_ARGUMENT: issue_evidence_handle requires non-empty session_id and blob_hash".to_owned(),
        ));
    }
    let seq = HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = clock::now_ms();
    let rand_bits = RandomState::new().build_hasher().finish();
    let pid = std::process::id();
    let digest =
        blake3::hash(format!("evh-nonce:{pid}:{now}:{seq}:{rand_bits}:{session_id}:{blob_hash}").as_bytes()).to_hex();
    let handle = format!("evh_{}", &digest[..24]);
    let source_tool = if meta.source_tool.trim().is_empty() { "bash" } else { meta.source_tool.trim() };
    tx.execute_cached(
        "INSERT INTO evidence_handle(
            handle, session_id, blob_hash, captured_bytes,
            stdout_truncated, stderr_truncated, stdout_lossy, stderr_lossy,
            streams_merged_not_interleaved, source_tool, read_bytes, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11)",
        params![
            handle,
            session_id,
            blob_hash,
            i64::try_from(meta.captured_bytes).unwrap_or(i64::MAX),
            i32::from(meta.stdout_truncated),
            i32::from(meta.stderr_truncated),
            i32::from(meta.stdout_lossy),
            i32::from(meta.stderr_lossy),
            i32::from(meta.streams_merged_not_interleaved),
            source_tool,
            now,
        ],
    )?;
    Ok(handle)
}

/// A handle as it was issued, and how much of it was read back.
struct StoredHandle {
    blob_hash: String,
    read_bytes: usize,
    meta: EvidenceHandleMeta,
}

fn find_handle(conn: &Connection, session_id: &str, handle: &str) -> Result<Option<StoredHandle>, StoreError> {
    let found = conn
        .query_row_cached(
            "SELECT blob_hash, captured_bytes, stdout_truncated, stderr_truncated,
                    stdout_lossy, stderr_lossy, streams_merged_not_interleaved, read_bytes, source_tool
             FROM evidence_handle
             WHERE handle = ?1 AND session_id = ?2",
            params![handle, session_id],
            |r| {
                Ok(StoredHandle {
                    blob_hash: r.get(0)?,
                    read_bytes: byte_count(r.get(7)?),
                    meta: EvidenceHandleMeta {
                        captured_bytes: byte_count(r.get(1)?),
                        stdout_truncated: r.get(2)?,
                        stderr_truncated: r.get(3)?,
                        stdout_lossy: r.get(4)?,
                        stderr_lossy: r.get(5)?,
                        streams_merged_not_interleaved: r.get(6)?,
                        source_tool: r.get(8)?,
                    },
                })
            },
        )
        .optional()?;
    Ok(found)
}

fn byte_count(stored: i64) -> usize {
    usize::try_from(stored.max(0)).unwrap_or(usize::MAX)
}

fn read_evidence_slice_by_handle_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    req: &EvidenceSliceRequest<'_>,
) -> Result<HandleEvidenceSlice, StoreError> {
    let session_id = req.session_id.trim();
    let handle = req.handle.trim();
    if session_id.is_empty() || handle.is_empty() {
        return Err(StoreError::InvalidArgument(
            "INVALID_ARGUMENT: evidence_slice requires non-empty session_id and handle".to_owned(),
        ));
    }
    if is_bare_blake3_hex(handle) {
        return Err(StoreError::InvalidArgument(
            "INVALID_ARGUMENT: evidence_slice 'handle' must be an opaque session handle, not a bare BLAKE3 hash"
                .to_owned(),
        ));
    }
    // A handle of another session gets the same answer as one that does not exist.
    let Some(StoredHandle { blob_hash, read_bytes, meta }) = find_handle(tx, session_id, handle)? else {
        return Err(StoreError::InvalidArgument(
            "PERMISSION_DENIED: evidence handle is not accessible in the current session".to_owned(),
        ));
    };
    let quota_left = if matches!(meta.source_tool.as_str(), RUN_CODE_OUTPUT_SOURCE | SUBAGENT_REPORT_SOURCE) {
        usize::MAX
    } else {
        let max_handle = req.max_handle_bytes.unwrap_or(DEFAULT_MAX_HANDLE_READ_BYTES);
        max_handle.saturating_sub(read_bytes).min(session_quota_left(tx, session_id, req.max_session_bytes)?)
    };
    if quota_left == 0 {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice cumulative read quota exhausted for this session/handle".to_owned(),
        ));
    }

    // Output that is gone or damaged is an answer the model can act on, not an error.
    let unavailable = |content_type: String| {
        HandleEvidenceSlice {
        handle: handle.to_owned(),
        anchor: req.anchor.as_str().to_owned(),
        slice_start: 0,
        slice_end: 0,
        next_offset: 0,
        has_more: false,
        captured_bytes: meta.captured_bytes,
        text: String::new(),
        stdout_truncated: meta.stdout_truncated,
        stderr_truncated: meta.stderr_truncated,
        stdout_lossy: meta.stdout_lossy,
        stderr_lossy: meta.stderr_lossy,
        streams_merged_not_interleaved: meta.streams_merged_not_interleaved,
        content_type,
        clipped: false,
        available: false,
        error_code: Some("EVIDENCE_UNAVAILABLE".to_owned()),
        message: Some("The evidence is missing: the stored output is not there, was removed or failed its check, and cannot be restored".to_owned()),
    }
    };
    let Some(record) = get_blob_meta_with_conn(tx, &blob_hash)? else {
        return Ok(unavailable("text/plain; charset=utf-8".to_owned()));
    };
    let window = match EvidenceWindow::load(tx, root_dir, &record, req.anchor, req.offset) {
        Ok(window) => window,
        Err(error @ StoreError::Sqlite(_)) => return Err(error),
        Err(_) => return Ok(unavailable(record.blob_ref.media_type)),
    };
    window.check_offset(req.offset, "captured_bytes")?;
    let page = window.page(req.anchor, req.offset, req.limit, quota_left)?;

    tx.execute_cached(
        "UPDATE evidence_handle SET read_bytes = read_bytes + ?1 WHERE handle = ?2",
        params![i64::try_from(page.end - page.start).unwrap_or(i64::MAX), handle],
    )?;
    record_read(tx, session_id, handle, req.caller, req.anchor, &page)?;
    Ok(HandleEvidenceSlice {
        slice_start: page.start,
        slice_end: page.end,
        next_offset: page.next_offset,
        has_more: page.has_more,
        captured_bytes: window.total_len,
        text: page.text,
        clipped: page.clipped,
        available: true,
        error_code: None,
        message: None,
        ..unavailable(record.blob_ref.media_type)
    })
}

/// Bytes the session may still read back. Reads of the outputs without a quota do not count.
fn session_quota_left(conn: &Connection, session_id: &str, max_bytes: Option<usize>) -> Result<usize, StoreError> {
    let read = conn.query_row_cached(
        "SELECT COALESCE(SUM(bytes_read), 0) FROM evidence_read_log WHERE session_id = ?1
           AND handle NOT IN (
               SELECT handle FROM evidence_handle
               WHERE session_id = ?1 AND source_tool IN (?2, ?3)
           )",
        params![session_id, RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE],
        |r| r.get(0),
    )?;
    Ok(max_bytes.unwrap_or(DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES).saturating_sub(byte_count(read)))
}

fn read_meter_key(session_id: &str) -> String {
    format!("evidence_read_meter:{session_id}")
}

/// Adds a page to the read log of the session and to the totals the usage view shows.
fn record_read(
    tx: &Transaction<'_>,
    session_id: &str,
    source: &str,
    caller: &str,
    anchor: EvidenceAnchor,
    page: &EvidencePage,
) -> Result<(), StoreError> {
    let now = clock::now_ms();
    let caller = if caller.trim().is_empty() { "gateway" } else { caller.trim() };
    tx.execute_cached(
        "INSERT INTO evidence_read_log(
            session_id, handle, caller, anchor, slice_start, slice_end, bytes_read, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session_id,
            source,
            caller,
            anchor.as_str(),
            i64::try_from(page.start).unwrap_or(i64::MAX),
            i64::try_from(page.end).unwrap_or(i64::MAX),
            i64::try_from(page.end - page.start).unwrap_or(i64::MAX),
            now,
        ],
    )?;
    let (total_bytes, call_count): (i64, i64) = tx.query_row_cached(
        "SELECT COALESCE(SUM(bytes_read), 0), COUNT(*) FROM evidence_read_log WHERE session_id = ?1",
        params![session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let meter = json!({
        "session_id": session_id,
        "total_bytes": total_bytes,
        "call_count": call_count,
        "last_handle": source,
        "last_caller": caller,
        "updated_at_ms": now,
    });
    meta::set(tx, &read_meter_key(session_id), &meter)
}

fn read_evidence_slice_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    session_id: &str,
    blob_hash: &str,
    offset: usize,
    limit: Option<usize>,
    caller: &str,
    max_session_bytes: Option<usize>,
) -> Result<EvidenceSlice, StoreError> {
    let session_id = session_id.trim();
    let blob_hash = blob_hash.trim();
    if session_id.is_empty() || blob_hash.is_empty() {
        return Err(StoreError::InvalidArgument(
            "INVALID_ARGUMENT: evidence_slice requires non-empty session_id and ref".to_owned(),
        ));
    }
    let quota_left = session_quota_left(tx, session_id, max_session_bytes)?;
    if quota_left == 0 {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice cumulative read quota exhausted for this session".to_owned(),
        ));
    }
    let event_ids: Vec<String> = tx
        .prepare_cached(
            "SELECT e.event_id
             FROM event_blob eb
             JOIN event e ON e.event_id = eb.event_id
             WHERE eb.blob_hash = ?1 AND e.stream_id = ?2
             ORDER BY e.gseq DESC",
        )?
        .query_map(params![blob_hash, session_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    if event_ids.is_empty() {
        return Err(StoreError::InvalidArgument(
            "PERMISSION_DENIED: evidence ref is not accessible in the current session".to_owned(),
        ));
    }

    let anchor = EvidenceAnchor::Head;
    let record = get_blob_meta_with_conn(tx, blob_hash)?
        .ok_or_else(|| StoreError::NotFound { entity: "blob", id: blob_hash.to_owned() })?;
    let window = EvidenceWindow::load(tx, root_dir, &record, anchor, offset)?;
    window.check_offset(offset, "total_len")?;
    let page = window.page(anchor, offset, limit, quota_left)?;
    let truncated = resolve_evidence_truncated(tx, root_dir, session_id, blob_hash, &event_ids)?;
    record_read(tx, session_id, &format!("ref:{blob_hash}"), caller, anchor, &page)?;
    Ok(EvidenceSlice {
        blob_ref: record.blob_ref.blake3,
        offset: page.start,
        len: page.end - page.start,
        total_len: window.total_len,
        text: page.text,
        eof: !page.has_more,
        truncated,
        content_type: record.blob_ref.media_type,
        clipped: page.clipped,
    })
}

fn extract_truncated_from_meta_json(meta: &Value, target_hash: &str, allow_unreferenced_sibling: bool) -> Option<bool> {
    let obj = meta.as_object()?;
    let ref_matches = match obj.get("output_ref") {
        Some(Value::Object(r)) => r.get("blake3").and_then(Value::as_str) == Some(target_hash),
        Some(Value::String(s)) => s == target_hash,
        None | Some(Value::Null) => allow_unreferenced_sibling,
        _ => false,
    };
    if !ref_matches {
        return None;
    }
    let has_flag =
        obj.contains_key("truncated") || obj.contains_key("stdout_truncated") || obj.contains_key("stderr_truncated");
    if !has_flag {
        return None;
    }
    Some(
        obj.get("truncated").and_then(Value::as_bool).unwrap_or(false)
            || obj.get("stdout_truncated").and_then(Value::as_bool).unwrap_or(false)
            || obj.get("stderr_truncated").and_then(Value::as_bool).unwrap_or(false),
    )
}

fn resolve_evidence_truncated(
    conn: &Connection,
    root_dir: &Path,
    session_id: &str,
    target_hash: &str,
    event_ids: &[String],
) -> Result<bool, StoreError> {
    // 1. Check sibling output_meta / JSON blobs directly linked on the owning event(s).
    let mut sibling_stmt = conn.prepare_cached(
        "SELECT eb.blob_hash
         FROM event_blob eb
         JOIN blob b ON b.hash = eb.blob_hash
         WHERE eb.event_id = ?1
           AND eb.blob_hash != ?2
           AND (eb.purpose = 'output_meta' OR b.media_type = 'application/json')",
    )?;
    for ev_id in event_ids {
        let hashes: Vec<String> = sibling_stmt
            .query_map(params![ev_id, target_hash], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for cand_hash in hashes {
            if let Ok(Some(bytes)) = get_blob_with_conn(conn, root_dir, &cand_hash) {
                if let Ok(meta) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(trunc) = extract_truncated_from_meta_json(&meta, target_hash, true) {
                        return Ok(trunc);
                    }
                }
            }
        }
    }
    // 2. Check truncation metadata directly on the owning event payload(s).
    let mut payload_stmt = conn.prepare_cached("SELECT payload_json FROM event WHERE event_id = ?1")?;
    for ev_id in event_ids {
        if let Some(raw_payload) = payload_stmt.query_row(params![ev_id], |r| r.get::<_, String>(0)).optional()? {
            if let Ok(payload) = serde_json::from_str::<Value>(&raw_payload) {
                if let Some(trunc) = extract_truncated_from_meta_json(&payload, target_hash, true) {
                    return Ok(trunc);
                }
                if let Some(err_obj) = payload.get("error") {
                    if let Some(trunc) = extract_truncated_from_meta_json(err_obj, target_hash, true) {
                        return Ok(trunc);
                    }
                }
            }
        }
    }
    // 3. Indexed session-scoped fallback in evidence_handle (avoids full-session blob JSON scans).
    let handle_truncated: Option<i64> = conn
        .prepare_cached(
            "SELECT MAX(CASE WHEN stdout_truncated != 0 OR stderr_truncated != 0 THEN 1 ELSE 0 END)
             FROM evidence_handle
             WHERE session_id = ?1 AND blob_hash = ?2",
        )?
        .query_row(params![session_id, target_hash], |r| r.get(0))?;
    if let Some(flag) = handle_truncated {
        return Ok(flag != 0);
    }
    // Unlinked JSON blobs have no session provenance, even for identical output bytes.
    Ok(false)
}

impl Store {
    pub fn issue_evidence_handle(
        &self,
        session_id: &str,
        blob_hash: &str,
        meta: EvidenceHandleMeta,
    ) -> Result<String, StoreError> {
        let sid = session_id.to_owned();
        let hash = blob_hash.to_owned();
        self.write_with(move |tx, _| issue_evidence_handle_in_tx(tx, &sid, &hash, &meta))
    }

    pub fn read_evidence_slice_metered(
        &self,
        session_id: &str,
        blob_hash: &str,
        offset: usize,
        limit: Option<usize>,
        caller: &str,
        max_session_bytes: Option<usize>,
    ) -> Result<EvidenceSlice, StoreError> {
        let root_dir = self.root_dir().to_path_buf();
        let sid = session_id.to_owned();
        let hash = blob_hash.to_owned();
        let caller = caller.to_owned();
        self.read_with(|conn| {
            verify_evidence_file(conn, &root_dir, hash.trim());
            Ok(())
        })?;
        self.write_with(move |tx, _| {
            read_evidence_slice_in_tx(tx, &root_dir, &sid, &hash, offset, limit, &caller, max_session_bytes)
        })
    }

    pub fn read_evidence_slice_by_handle(
        &self,
        req: EvidenceSliceRequest<'_>,
    ) -> Result<HandleEvidenceSlice, StoreError> {
        let root_dir = self.root_dir().to_path_buf();
        let [session_id, handle, caller] = [req.session_id, req.handle, req.caller].map(str::to_owned);
        let EvidenceSliceRequest { anchor, offset, limit, max_handle_bytes, max_session_bytes, .. } = req;
        self.read_with(|conn| {
            if let Some(stored) = find_handle(conn, session_id.trim(), handle.trim())? {
                verify_evidence_file(conn, &root_dir, &stored.blob_hash);
            }
            Ok(())
        })?;
        self.write_with(move |tx, _| {
            let req = EvidenceSliceRequest {
                session_id: &session_id,
                handle: &handle,
                anchor,
                offset,
                limit,
                caller: &caller,
                max_handle_bytes,
                max_session_bytes,
            };
            read_evidence_slice_by_handle_in_tx(tx, &root_dir, &req)
        })
    }

    pub fn evidence_read_meter(&self, session_id: &str) -> Result<Option<Value>, StoreError> {
        self.read_with(|conn| meta::get(conn, &read_meter_key(session_id.trim())))
    }
}
