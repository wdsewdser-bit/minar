//! Evidence: long tool output that the model reads page by page, through a handle or by position.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::clock;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use self::window::{evidence_window, slice_utf8_safe, slice_utf8_safe_anchored, verify_evidence_file};
use crate::blobs::{get_blob_meta_with_conn, get_blob_with_conn, is_bare_blake3_hex, BlobStorageKind};
use crate::cached_sql::CachedSql;
use crate::writer::Store;
use crate::StoreError;

mod window;

pub const MAX_EVIDENCE_SLICE_BYTES: usize = 8192;
pub const DEFAULT_MAX_HANDLE_READ_BYTES: usize = 32 * 1024;
/// run_code 超限输出的句柄来源：模型自己打印的内容，分页读回不受累计配额限制。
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

pub fn issue_evidence_handle_in_tx(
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

pub fn read_evidence_slice_by_handle_in_tx(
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

    // 1. Lookup handle in session-scoped ledger. Do not leak existence across sessions.
    let row = tx
        .query_row_cached(
            "SELECT blob_hash, captured_bytes, stdout_truncated, stderr_truncated,
                    stdout_lossy, stderr_lossy, streams_merged_not_interleaved, read_bytes, source_tool
             FROM evidence_handle
             WHERE handle = ?1 AND session_id = ?2",
            params![handle, session_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i32>(2)? != 0,
                    r.get::<_, i32>(3)? != 0,
                    r.get::<_, i32>(4)? != 0,
                    r.get::<_, i32>(5)? != 0,
                    r.get::<_, i32>(6)? != 0,
                    r.get::<_, i64>(7)?,
                    r.get::<_, String>(8)?,
                ))
            },
        )
        .optional()?;

    let Some((
        blob_hash,
        captured_bytes_i64,
        stdout_truncated,
        stderr_truncated,
        stdout_lossy,
        stderr_lossy,
        streams_merged_not_interleaved,
        handle_read_i64,
        source_tool,
    )) = row
    else {
        return Err(StoreError::InvalidArgument(
            "PERMISSION_DENIED: evidence handle is not accessible in the current session".to_owned(),
        ));
    };

    let captured_bytes_meta = usize::try_from(captured_bytes_i64.max(0)).unwrap_or(0);
    let handle_read_bytes = usize::try_from(handle_read_i64.max(0)).unwrap_or(0);

    // 2. Enforce per-handle and per-session cumulative read-back quotas.
    let is_exempt = matches!(source_tool.as_str(), RUN_CODE_OUTPUT_SOURCE | SUBAGENT_REPORT_SOURCE);
    let rem_quota = if is_exempt {
        usize::MAX
    } else {
        let session_read_i64: i64 = tx.query_row_cached(
            "SELECT COALESCE(SUM(bytes_read), 0) FROM evidence_read_log WHERE session_id = ?1
               AND handle NOT IN (
                   SELECT handle FROM evidence_handle
                   WHERE session_id = ?1 AND source_tool IN (?2, ?3)
               )",
            params![session_id, RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE],
            |r| r.get(0),
        )?;
        let session_read_bytes = usize::try_from(session_read_i64.max(0)).unwrap_or(0);
        let max_handle = req.max_handle_bytes.unwrap_or(DEFAULT_MAX_HANDLE_READ_BYTES);
        let max_session = req.max_session_bytes.unwrap_or(DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES);
        let rem_handle = max_handle.saturating_sub(handle_read_bytes);
        let rem_session = max_session.saturating_sub(session_read_bytes);
        rem_handle.min(rem_session)
    };
    if rem_quota == 0 {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice cumulative read quota exhausted for this session/handle".to_owned(),
        ));
    }

    // 3. Load and verify blob; fail-open with explicit EVIDENCE_UNAVAILABLE if missing/evicted/corrupted.
    let unavailable = |content_type: String| HandleEvidenceSlice {
        handle: handle.to_owned(),
        anchor: req.anchor.as_str().to_owned(),
        slice_start: 0,
        slice_end: 0,
        next_offset: 0,
        has_more: false,
        captured_bytes: captured_bytes_meta,
        text: String::new(),
        stdout_truncated,
        stderr_truncated,
        stdout_lossy,
        stderr_lossy,
        streams_merged_not_interleaved,
        content_type,
        clipped: false,
        available: false,
        error_code: Some("EVIDENCE_UNAVAILABLE".to_owned()),
        message: Some("证据缺失：原始输出 Blob 不存在、已被清理或校验失败，无法从证据存储恢复".to_owned()),
    };

    let Some(record) = get_blob_meta_with_conn(tx, &blob_hash)? else {
        return Ok(unavailable("text/plain; charset=utf-8".to_owned()));
    };
    let expected_len = match usize::try_from(record.blob_ref.bytes) {
        Ok(n) => n,
        Err(_) => return Ok(unavailable(record.blob_ref.media_type)),
    };
    let (bytes, base) = match record.storage {
        BlobStorageKind::Evicted => {
            return Ok(unavailable(record.blob_ref.media_type));
        }
        BlobStorageKind::File => {
            let Some(rel) = record.relpath.as_deref() else {
                return Ok(unavailable(record.blob_ref.media_type));
            };
            let path = root_dir.join(rel);
            match evidence_window(&path, expected_len, &blob_hash, req.anchor, req.offset) {
                Ok(Some(window)) => window,
                _ => return Ok(unavailable(record.blob_ref.media_type)),
            }
        }
        BlobStorageKind::Inline => {
            let inline_data: Option<Vec<u8>> = tx
                .query_row_cached("SELECT inline_data FROM blob WHERE hash = ?1", params![&blob_hash], |r| r.get(0))
                .optional()?
                .flatten();
            let Some(data) = inline_data else {
                return Ok(unavailable(record.blob_ref.media_type));
            };
            if data.len() != expected_len || blake3::hash(&data).to_hex().as_str() != blob_hash {
                return Ok(unavailable(record.blob_ref.media_type));
            }
            (data, 0)
        }
    };

    // 4. Offset bounds check.
    let total_len = expected_len;
    if (total_len == 0 && req.offset > 0) || (total_len > 0 && req.offset >= total_len) {
        return Err(StoreError::InvalidArgument(format!(
            "OUT_OF_BOUNDS: evidence_slice offset {} is out of bounds (captured_bytes: {total_len})",
            req.offset
        )));
    }

    // 5. Limit clamping (max 8192 bytes and remaining quota).
    let requested_limit = req.limit.unwrap_or(MAX_EVIDENCE_SLICE_BYTES);
    let capped_limit = requested_limit.min(MAX_EVIDENCE_SLICE_BYTES);
    let effective_limit = capped_limit.min(rem_quota);
    let clipped = requested_limit > effective_limit;

    // 6. UTF-8 boundary safe anchored slicing.
    let local_offset = match req.anchor {
        EvidenceAnchor::Head => req.offset - base,
        EvidenceAnchor::Tail => req.offset - (total_len - base - bytes.len()),
    };
    let (start, end, text, _, _) = slice_utf8_safe_anchored(&bytes, req.anchor, local_offset, effective_limit);
    let (slice_start, slice_end) = (base + start, base + end);
    let next_offset = match req.anchor {
        EvidenceAnchor::Head => slice_end,
        EvidenceAnchor::Tail => total_len - slice_start,
    };
    let has_more = next_offset < total_len;
    let bytes_read = slice_end.saturating_sub(slice_start);
    // Remaining quota smaller than the next UTF-8 character would otherwise yield the same
    // empty page forever without ever reaching QUOTA_EXCEEDED.
    if bytes_read == 0 && has_more && effective_limit > 0 && effective_limit < capped_limit {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice remaining read quota is smaller than the next UTF-8 character".to_owned(),
        ));
    }

    // 7. Record read-back metering in handle table, read log, and meta summary.
    let now = clock::now_ms();
    let caller = if req.caller.trim().is_empty() { "gateway" } else { req.caller.trim() };
    tx.execute_cached(
        "UPDATE evidence_handle SET read_bytes = read_bytes + ?1 WHERE handle = ?2",
        params![i64::try_from(bytes_read).unwrap_or(i64::MAX), handle],
    )?;
    tx.execute_cached(
        "INSERT INTO evidence_read_log(
            session_id, handle, caller, anchor, slice_start, slice_end, bytes_read, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session_id,
            handle,
            caller,
            req.anchor.as_str(),
            i64::try_from(slice_start).unwrap_or(i64::MAX),
            i64::try_from(slice_end).unwrap_or(i64::MAX),
            i64::try_from(bytes_read).unwrap_or(i64::MAX),
            now,
        ],
    )?;
    let (total_read_bytes, total_calls): (i64, i64) = tx.query_row_cached(
        "SELECT COALESCE(SUM(bytes_read), 0), COUNT(*) FROM evidence_read_log WHERE session_id = ?1",
        params![session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let meter_val = serde_json::json!({
        "session_id": session_id,
        "total_bytes": total_read_bytes,
        "call_count": total_calls,
        "last_handle": handle,
        "last_caller": caller,
        "updated_at_ms": now,
    });
    tx.execute_cached(
        "INSERT INTO meta(key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![format!("evidence_read_meter:{session_id}"), meter_val.to_string()],
    )?;

    Ok(HandleEvidenceSlice {
        handle: handle.to_owned(),
        anchor: req.anchor.as_str().to_owned(),
        slice_start,
        slice_end,
        next_offset,
        has_more,
        captured_bytes: total_len,
        text,
        stdout_truncated,
        stderr_truncated,
        stdout_lossy,
        stderr_lossy,
        streams_merged_not_interleaved,
        content_type: record.blob_ref.media_type,
        clipped,
        available: true,
        error_code: None,
        message: None,
    })
}

fn record_evidence_read_in_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    handle_or_ref: &str,
    caller: &str,
    anchor: &str,
    slice_start: usize,
    slice_end: usize,
    bytes_read: usize,
) -> Result<(), StoreError> {
    let now = clock::now_ms();
    let caller = if caller.trim().is_empty() { "gateway" } else { caller.trim() };
    tx.execute_cached(
        "INSERT INTO evidence_read_log(
            session_id, handle, caller, anchor, slice_start, slice_end, bytes_read, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            session_id,
            handle_or_ref,
            caller,
            anchor,
            i64::try_from(slice_start).unwrap_or(i64::MAX),
            i64::try_from(slice_end).unwrap_or(i64::MAX),
            i64::try_from(bytes_read).unwrap_or(i64::MAX),
            now,
        ],
    )?;
    let (total_read_bytes, total_calls): (i64, i64) = tx.query_row_cached(
        "SELECT COALESCE(SUM(bytes_read), 0), COUNT(*) FROM evidence_read_log WHERE session_id = ?1",
        params![session_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let meter_val = serde_json::json!({
        "session_id": session_id,
        "total_bytes": total_read_bytes,
        "call_count": total_calls,
        "last_handle": handle_or_ref,
        "last_caller": caller,
        "updated_at_ms": now,
    });
    tx.execute_cached(
        "INSERT INTO meta(key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![format!("evidence_read_meter:{session_id}"), meter_val.to_string()],
    )?;
    Ok(())
}

pub fn read_evidence_slice_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    session_id: &str,
    blob_hash: &str,
    offset: usize,
    limit: Option<usize>,
    caller: &str,
    max_session_bytes: Option<usize>,
) -> Result<EvidenceSlice, StoreError> {
    let sid = session_id.trim();
    let session_read_i64: i64 = tx.query_row_cached(
        "SELECT COALESCE(SUM(bytes_read), 0) FROM evidence_read_log WHERE session_id = ?1
           AND handle NOT IN (
               SELECT handle FROM evidence_handle
               WHERE session_id = ?1 AND source_tool IN (?2, ?3)
           )",
        params![sid, RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE],
        |r| r.get(0),
    )?;
    let session_read_bytes = usize::try_from(session_read_i64.max(0)).unwrap_or(0);
    let max_session = max_session_bytes.unwrap_or(DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES);
    let rem_session = max_session.saturating_sub(session_read_bytes);
    if rem_session == 0 {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice cumulative read quota exhausted for this session".to_owned(),
        ));
    }
    let slice = read_evidence_slice_core(tx, root_dir, session_id, blob_hash, offset, limit, Some(rem_session))?;
    record_evidence_read_in_tx(
        tx,
        sid,
        &format!("ref:{}", blob_hash.trim()),
        caller,
        "head",
        slice.offset,
        slice.offset.saturating_add(slice.len),
        slice.len,
    )?;
    Ok(slice)
}

fn read_evidence_slice_core(
    conn: &Connection,
    root_dir: &Path,
    session_id: &str,
    blob_hash: &str,
    offset: usize,
    limit: Option<usize>,
    rem_session_quota: Option<usize>,
) -> Result<EvidenceSlice, StoreError> {
    let session_id = session_id.trim();
    let blob_hash = blob_hash.trim();
    if session_id.is_empty() || blob_hash.is_empty() {
        return Err(StoreError::InvalidArgument(
            "INVALID_ARGUMENT: evidence_slice requires non-empty session_id and ref".to_owned(),
        ));
    }

    let event_ids: Vec<String> = {
        let mut stmt = conn.prepare_cached(
            "SELECT e.event_id
             FROM event_blob eb
             JOIN event e ON e.event_id = eb.event_id
             WHERE eb.blob_hash = ?1 AND e.stream_id = ?2
             ORDER BY e.gseq DESC",
        )?;
        let rows = stmt.query_map(params![blob_hash, session_id], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    if event_ids.is_empty() {
        return Err(StoreError::InvalidArgument(
            "PERMISSION_DENIED: evidence ref is not accessible in the current session".to_owned(),
        ));
    }

    let Some(record) = get_blob_meta_with_conn(conn, blob_hash)? else {
        return Err(StoreError::NotFound { entity: "blob", id: blob_hash.to_owned() });
    };
    let expected_len = usize::try_from(record.blob_ref.bytes)
        .map_err(|_| StoreError::InvalidArgument(format!("blob byte_len overflow for {blob_hash}")))?;
    let (bytes, base) = match record.storage {
        BlobStorageKind::Evicted => {
            return Err(StoreError::NotFound { entity: "blob", id: blob_hash.to_owned() });
        }
        BlobStorageKind::File => {
            let rel = record
                .relpath
                .as_deref()
                .ok_or_else(|| StoreError::InvalidArgument(format!("missing relpath for file blob {blob_hash}")))?;
            let path = root_dir.join(rel);
            if !path.exists() {
                return Err(StoreError::NotFound { entity: "blob_file", id: blob_hash.to_owned() });
            }
            evidence_window(&path, expected_len, blob_hash, EvidenceAnchor::Head, offset)?.ok_or_else(|| {
                StoreError::InvalidArgument(format!(
                    "EVIDENCE_BLOB_CORRUPTED: disk blob '{blob_hash}' failed integrity check"
                ))
            })?
        }
        BlobStorageKind::Inline => {
            let inline_data: Option<Vec<u8>> = conn
                .query_row_cached("SELECT inline_data FROM blob WHERE hash = ?1", params![blob_hash], |r| r.get(0))
                .optional()?
                .flatten();
            let Some(data) = inline_data else {
                return Err(StoreError::NotFound { entity: "blob", id: blob_hash.to_owned() });
            };
            if data.len() != expected_len || blake3::hash(&data).to_hex().as_str() != blob_hash {
                return Err(StoreError::InvalidArgument(format!(
                    "EVIDENCE_BLOB_CORRUPTED: inline blob '{blob_hash}' failed integrity check"
                )));
            }
            (data, 0)
        }
    };

    let total_len = expected_len;
    if (total_len == 0 && offset > 0) || (total_len > 0 && offset >= total_len) {
        return Err(StoreError::InvalidArgument(format!(
            "OUT_OF_BOUNDS: evidence_slice offset {offset} is out of bounds (total_len: {total_len})"
        )));
    }

    let requested_limit = limit.unwrap_or(MAX_EVIDENCE_SLICE_BYTES);
    let capped_limit = requested_limit.min(MAX_EVIDENCE_SLICE_BYTES);
    let effective_limit = match rem_session_quota {
        Some(q) => capped_limit.min(q),
        None => capped_limit,
    };
    let clipped = requested_limit > effective_limit;

    let (start, text, len, _) = slice_utf8_safe(&bytes, offset - base, effective_limit);
    let actual_offset = base + start;
    let eof = actual_offset + len == total_len;
    if len == 0 && !eof && effective_limit > 0 && effective_limit < capped_limit {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice remaining read quota is smaller than the next UTF-8 character".to_owned(),
        ));
    }
    let truncated = resolve_evidence_truncated(conn, root_dir, session_id, blob_hash, &event_ids)?;

    Ok(EvidenceSlice {
        blob_ref: record.blob_ref.blake3,
        offset: actual_offset,
        len,
        total_len,
        text,
        eof,
        truncated,
        content_type: record.blob_ref.media_type,
        clipped,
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
        let session_id = req.session_id.to_owned();
        let handle = req.handle.to_owned();
        let anchor = req.anchor;
        let offset = req.offset;
        let limit = req.limit;
        let caller = req.caller.to_owned();
        let max_handle_bytes = req.max_handle_bytes;
        let max_session_bytes = req.max_session_bytes;
        self.read_with(|conn| {
            let hash: Option<String> = conn
                .query_row_cached(
                    "SELECT blob_hash FROM evidence_handle WHERE handle = ?1 AND session_id = ?2",
                    params![handle.trim(), session_id.trim()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(hash) = hash {
                verify_evidence_file(conn, &root_dir, &hash);
            }
            Ok(())
        })?;
        self.write_with(move |tx, _| {
            read_evidence_slice_by_handle_in_tx(
                tx,
                &root_dir,
                &EvidenceSliceRequest {
                    session_id: &session_id,
                    handle: &handle,
                    anchor,
                    offset,
                    limit,
                    caller: &caller,
                    max_handle_bytes,
                    max_session_bytes,
                },
            )
        })
    }

    pub fn evidence_read_meter(&self, session_id: &str) -> Result<Option<Value>, StoreError> {
        let key = format!("evidence_read_meter:{}", session_id.trim());
        self.read_with(|conn| {
            let raw: Option<String> = conn
                .query_row_cached("SELECT value_json FROM meta WHERE key = ?1", params![key], |r| r.get(0))
                .optional()?;
            match raw {
                Some(s) => Ok(Some(serde_json::from_str(&s)?)),
                None => Ok(None),
            }
        })
    }
}
