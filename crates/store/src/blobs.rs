use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use harness_types::BlobRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::StoreError;

pub const INLINE_BLOB_THRESHOLD: usize = 32 * 1024;
pub const DEFAULT_FAIL_CLOSED_FREE_BYTES: u64 = 1024 * 1024 * 1024;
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

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpaceBudget {
    pub fail_closed_free_bytes: u64,
    pub simulated_free_bytes: Option<u64>,
}

impl Default for DiskSpaceBudget {
    fn default() -> Self {
        Self {
            fail_closed_free_bytes: DEFAULT_FAIL_CLOSED_FREE_BYTES,
            simulated_free_bytes: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlobStorageKind {
    Inline,
    File,
    Evicted,
}

impl BlobStorageKind {
    pub fn from_db_str(s: &str) -> Result<Self, StoreError> {
        match s {
            "inline" => Ok(Self::Inline),
            "file" => Ok(Self::File),
            "evicted" => Ok(Self::Evicted),
            other => Err(StoreError::InvalidArgument(format!(
                "unknown blob storage kind: {other}"
            ))),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobRecord {
    pub blob_ref: BlobRef,
    pub storage: BlobStorageKind,
    pub relpath: Option<String>,
    pub created_at_ms: i64,
}

pub(crate) struct StagedTmpFile {
    path: Option<PathBuf>,
}

impl StagedTmpFile {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StagedTmpFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) enum StagedBlob {
    Inline {
        blob_ref: BlobRef,
        bytes: Vec<u8>,
    },
    File {
        blob_ref: BlobRef,
        staged_tmp: Option<StagedTmpFile>,
        /// Populated only when an existing valid disk blob was reused at stage time
        /// (`staged_tmp.is_none()`), in case concurrent orphan cleanup unlinks it before
        /// the write transaction begins.
        fallback_bytes: Option<Vec<u8>>,
    },
}

impl StagedBlob {
    pub(crate) fn blob_ref(&self) -> &BlobRef {
        match self {
            Self::Inline { blob_ref, .. } | Self::File { blob_ref, .. } => blob_ref,
        }
    }

    pub(crate) fn staged_new_file(&self) -> bool {
        matches!(self, Self::File { staged_tmp: Some(_), .. })
    }
}

fn check_disk_space_budget(
    root_dir: &Path,
    required: u64,
    budget: DiskSpaceBudget,
) -> Result<(), StoreError> {
    let available = match budget.simulated_free_bytes {
        Some(v) => v,
        None => available_disk_bytes(root_dir)?,
    };
    if available < budget.fail_closed_free_bytes
        || required > available
        || available - required < budget.fail_closed_free_bytes
    {
        return Err(StoreError::StorageFull {
            available_bytes: available,
            required_bytes: required,
        });
    }
    Ok(())
}

fn has_expected_file_len(path: &Path, expected_len: usize) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.len() == expected_len as u64)
        .unwrap_or(false)
}

/// Compute BLAKE3 and stage large blob files to a synced temporary file OUTSIDE
/// the SQLite `BEGIN IMMEDIATE` write lock.
pub(crate) fn stage_blob_outside_tx(
    root_dir: &Path,
    bytes: &[u8],
    media_type: &str,
    budget: DiskSpaceBudget,
) -> Result<StagedBlob, StoreError> {
    let blob_ref = BlobRef::from_bytes(bytes, media_type);
    stage_blob_with_ref_outside_tx(root_dir, bytes, blob_ref, budget)
}

pub(crate) fn stage_blob_with_ref_outside_tx(
    root_dir: &Path,
    bytes: &[u8],
    blob_ref: BlobRef,
    budget: DiskSpaceBudget,
) -> Result<StagedBlob, StoreError> {
    if bytes.len() <= INLINE_BLOB_THRESHOLD {
        return Ok(StagedBlob::Inline {
            blob_ref,
            bytes: bytes.to_vec(),
        });
    }

    check_disk_space_budget(root_dir, bytes.len() as u64, budget)?;
    let blobs_dir = root_dir.join("blobs");
    fs::create_dir_all(&blobs_dir)?;
    let final_path = blobs_dir.join(&blob_ref.blake3);

    if fs::metadata(&final_path).is_ok()
        && is_valid_disk_blob(&final_path, bytes.len(), &blob_ref.blake3)
    {
        return Ok(StagedBlob::File {
            blob_ref,
            staged_tmp: None,
            fallback_bytes: Some(bytes.to_vec()),
        });
    }

    let tmp_path = write_staged_tmp_file(&blobs_dir, &blob_ref.blake3, bytes, true)?;
    Ok(StagedBlob::File {
        blob_ref,
        staged_tmp: Some(StagedTmpFile::new(tmp_path)),
        fallback_bytes: None,
    })
}

/// Commit a pre-staged blob inside `BEGIN IMMEDIATE` without re-hashing or `sync_all()`.
pub(crate) fn commit_staged_blob_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    staged: StagedBlob,
    now_ms: i64,
    created_files: &mut Vec<PathBuf>,
) -> Result<BlobRef, StoreError> {
    match staged {
        StagedBlob::Inline { blob_ref, bytes } => {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT storage FROM blob WHERE hash = ?1",
                    params![blob_ref.blake3],
                    |row| row.get(0),
                )
                .optional()?;
            if existing.as_deref() == Some("inline") {
                return Ok(blob_ref);
            }
            tx.execute(
                "INSERT INTO blob (hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'inline', ?5, NULL, ?6)
                 ON CONFLICT(hash) DO UPDATE SET
                   storage = 'inline',
                   inline_data = excluded.inline_data,
                   relpath = NULL",
                params![
                    blob_ref.blake3,
                    blob_ref.rev_short,
                    blob_ref.bytes as i64,
                    blob_ref.media_type,
                    bytes,
                    now_ms
                ],
            )?;
            Ok(blob_ref)
        }
        StagedBlob::File {
            blob_ref,
            mut staged_tmp,
            fallback_bytes,
        } => {
            let relpath = format!("blobs/{}", blob_ref.blake3);
            let final_path = root_dir.join(&relpath);
            let existing: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT storage, relpath FROM blob WHERE hash = ?1",
                    params![blob_ref.blake3],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let had_file_row =
                matches!(existing.as_ref(), Some((s, Some(r))) if s == "file" && r == &relpath);

            if let Some(mut tmp) = staged_tmp.take() {
                let tmp_path = tmp.path().expect("staged tmp path").to_path_buf();
                let renamed = match fs::rename(&tmp_path, &final_path) {
                    Ok(()) => {
                        tmp.disarm();
                        true
                    }
                    Err(err) if final_path.exists() => {
                        drop(tmp);
                        if is_valid_disk_blob(&final_path, blob_ref.bytes as usize, &blob_ref.blake3)
                        {
                            false
                        } else {
                            return Err(StoreError::Io(err));
                        }
                    }
                    Err(err) => return Err(StoreError::Io(err)),
                };
                if renamed && !had_file_row {
                    created_files.push(final_path);
                }
                if had_file_row {
                    return Ok(blob_ref);
                }
            } else if has_expected_file_len(&final_path, blob_ref.bytes as usize) {
                if had_file_row {
                    return Ok(blob_ref);
                }
            } else {
                let bytes = fallback_bytes.as_deref().ok_or_else(|| StoreError::NotFound {
                    entity: "blob_file",
                    id: blob_ref.blake3.clone(),
                })?;
                let blobs_dir = root_dir.join("blobs");
                fs::create_dir_all(&blobs_dir)?;
                write_atomic_blob_file_inner(
                    &blobs_dir,
                    &final_path,
                    &blob_ref.blake3,
                    bytes,
                    false,
                )?;
                if !had_file_row {
                    created_files.push(final_path);
                }
            }

            tx.execute(
                "INSERT INTO blob (hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, 'file', NULL, ?5, ?6)
                 ON CONFLICT(hash) DO UPDATE SET
                   storage = 'file',
                   inline_data = NULL,
                   relpath = excluded.relpath",
                params![
                    blob_ref.blake3,
                    blob_ref.rev_short,
                    blob_ref.bytes as i64,
                    blob_ref.media_type,
                    relpath,
                    now_ms
                ],
            )?;
            Ok(blob_ref)
        }
    }
}

#[allow(dead_code)]
pub(crate) fn put_blob_in_tx_with_budget(
    tx: &Transaction<'_>,
    root_dir: &Path,
    bytes: &[u8],
    media_type: &str,
    now_ms: i64,
    budget: DiskSpaceBudget,
    created_files: &mut Vec<PathBuf>,
) -> Result<BlobRef, StoreError> {
    let blob_ref = BlobRef::from_bytes(bytes, media_type);
    put_blob_with_ref_in_tx_with_budget(tx, root_dir, bytes, blob_ref, now_ms, budget, created_files)
}

pub(crate) fn put_blob_with_ref_in_tx_with_budget(
    tx: &Transaction<'_>,
    root_dir: &Path,
    bytes: &[u8],
    blob_ref: BlobRef,
    now_ms: i64,
    budget: DiskSpaceBudget,
    created_files: &mut Vec<PathBuf>,
) -> Result<BlobRef, StoreError> {
    if bytes.len() > INLINE_BLOB_THRESHOLD {
        check_disk_space_budget(root_dir, bytes.len() as u64, budget)?;
    }

    let existing: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT storage, relpath FROM blob WHERE hash = ?1",
            params![blob_ref.blake3],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    if bytes.len() <= INLINE_BLOB_THRESHOLD {
        if matches!(existing.as_ref(), Some((s, _)) if s == "inline") {
            return Ok(blob_ref);
        }
        tx.execute(
            "INSERT INTO blob (hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'inline', ?5, NULL, ?6)
             ON CONFLICT(hash) DO UPDATE SET
               storage = 'inline',
               inline_data = excluded.inline_data,
               relpath = NULL",
            params![
                blob_ref.blake3,
                blob_ref.rev_short,
                blob_ref.bytes as i64,
                blob_ref.media_type,
                bytes,
                now_ms
            ],
        )?;
        return Ok(blob_ref);
    }

    let relpath = format!("blobs/{}", blob_ref.blake3);
    let blobs_dir = root_dir.join("blobs");
    let final_path = root_dir.join(&relpath);
    let had_file_row =
        matches!(existing.as_ref(), Some((s, Some(r))) if s == "file" && r == &relpath);

    // Check existing custom relpath if it differs from canonical blobs/<hash>.
    if let Some((storage, Some(rel))) = existing.as_ref() {
        if storage == "file" && rel != &relpath {
            let path = root_dir.join(rel);
            if is_valid_disk_blob(&path, bytes.len(), &blob_ref.blake3) {
                return Ok(blob_ref);
            }
        }
    }

    // Verify canonical path at most once (avoid double re-read BLAKE3 on corrupt files).
    let canonical_valid =
        fs::metadata(&final_path).is_ok() && is_valid_disk_blob(&final_path, bytes.len(), &blob_ref.blake3);
    if had_file_row && canonical_valid {
        return Ok(blob_ref);
    }

    if !canonical_valid {
        fs::create_dir_all(&blobs_dir)?;
        write_atomic_blob_file_inner(&blobs_dir, &final_path, &blob_ref.blake3, bytes, false)?;
        if !had_file_row {
            created_files.push(final_path);
        }
    }

    if !had_file_row {
        tx.execute(
            "INSERT INTO blob (hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, 'file', NULL, ?5, ?6)
             ON CONFLICT(hash) DO UPDATE SET
               storage = 'file',
               inline_data = NULL,
               relpath = excluded.relpath",
            params![
                blob_ref.blake3,
                blob_ref.rev_short,
                blob_ref.bytes as i64,
                blob_ref.media_type,
                relpath,
                now_ms
            ],
        )?;
    }

    Ok(blob_ref)
}

pub fn is_valid_disk_blob(path: &Path, expected_len: usize, expected_blake3: &str) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected_len as u64 {
        return false;
    }
    match fs::read(path) {
        Ok(disk_bytes) => blake3::hash(&disk_bytes).to_hex().as_str() == expected_blake3,
        Err(_) => false,
    }
}

pub(crate) fn cleanup_stale_tmp_files(blobs_dir: &Path) {
    let Ok(entries) = fs::read_dir(blobs_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with(".tmp-") && path.is_file() {
                let _ = fs::remove_file(path);
            }
        }
    }
}

fn write_staged_tmp_file(
    blobs_dir: &Path,
    blake3_hex: &str,
    bytes: &[u8],
    sync: bool,
) -> Result<PathBuf, StoreError> {
    let tmp_path = create_unique_tmp_path(blobs_dir, blake3_hex)?;
    let write_result = (|| -> Result<(), StoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        if sync {
            file.sync_all()?;
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(tmp_path)
}

fn write_atomic_blob_file_inner(
    blobs_dir: &Path,
    final_path: &Path,
    blake3_hex: &str,
    bytes: &[u8],
    sync: bool,
) -> Result<(), StoreError> {
    let tmp_path = write_staged_tmp_file(blobs_dir, blake3_hex, bytes, sync)?;
    let rename_result = match fs::rename(&tmp_path, final_path) {
        Ok(()) => Ok(()),
        Err(err) if final_path.exists() => {
            let _ = fs::remove_file(&tmp_path);
            if is_valid_disk_blob(final_path, bytes.len(), blake3_hex) {
                Ok(())
            } else {
                Err(StoreError::Io(err))
            }
        }
        Err(err) => Err(StoreError::Io(err)),
    };

    if rename_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    rename_result
}

fn create_unique_tmp_path(blobs_dir: &Path, blake3_hex: &str) -> Result<PathBuf, StoreError> {
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = blobs_dir.join(format!(".tmp-{blake3_hex}-{pid}-{seq}"));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    Err(StoreError::InvalidArgument(
        "failed to allocate unique temporary blob file".to_owned(),
    ))
}

pub fn get_blob_with_conn(
    conn: &Connection,
    root_dir: &Path,
    hash: &str,
) -> Result<Option<Vec<u8>>, StoreError> {
    let row: Option<(String, Option<Vec<u8>>, Option<String>)> = conn
        .query_row(
            "SELECT storage, inline_data, relpath FROM blob WHERE hash = ?1",
            params![hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((storage, inline_data, relpath)) = row else {
        return Ok(None);
    };

    match storage.as_str() {
        "inline" => Ok(inline_data),
        "file" => {
            let rel = relpath.ok_or_else(|| {
                StoreError::InvalidArgument(format!("missing relpath for file blob {hash}"))
            })?;
            let bytes = fs::read(root_dir.join(rel))?;
            Ok(Some(bytes))
        }
        "evicted" => Ok(None),
        other => Err(StoreError::InvalidArgument(format!(
            "unknown blob storage kind: {other}"
        ))),
    }
}

/// Read an immutable reference under a strict allocation cap. Treat a stale,
/// corrupt, evicted or unreadable body as unavailable; never load an oversized
/// file just to discover that its length no longer matches the database.
pub fn read_verified_blob_with_conn(
    conn: &Connection,
    root_dir: &Path,
    reference: &BlobRef,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, StoreError> {
    use std::io::Read;

    let hash = &reference.blake3;
    if reference.bytes > max_bytes || !is_bare_blake3_hex(hash) || reference.rev_short != hash[..8] {
        return Ok(None);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT storage, CASE WHEN storage='inline' AND octet_length(inline_data)=byte_len THEN inline_data END
         FROM blob WHERE hash=?1 AND byte_len=?2 AND media_type=?3
           AND (storage='inline' OR (storage='file' AND relpath='blobs/'||hash))",
    )?;
    let mut rows = stmt.query(params![hash, reference.bytes, reference.media_type])?;
    let Some(row) = rows.next()? else { return Ok(None) };
    let bytes = if row.get::<_, String>(0)? == "inline" {
        let Some(data) = row.get::<_, Option<Vec<u8>>>(1)? else { return Ok(None) };
        data
    } else {
        let Ok(file) = fs::File::open(root_dir.join("blobs").join(hash)) else { return Ok(None) };
        let mut data = Vec::new();
        if file.take(reference.bytes.saturating_add(1)).read_to_end(&mut data).is_err() {
            return Ok(None);
        }
        data
    };
    Ok((bytes.len() as u64 == reference.bytes && blake3::hash(&bytes).to_hex().as_str() == hash)
        .then_some(bytes))
}

pub fn get_blob_meta_with_conn(
    conn: &Connection,
    hash: &str,
) -> Result<Option<BlobRecord>, StoreError> {
    let row: Option<(String, String, i64, String, String, Option<String>, i64)> = conn
        .query_row(
            "SELECT hash, rev_short, byte_len, media_type, storage, relpath, created_at_ms
             FROM blob WHERE hash = ?1",
            params![hash],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;

    row.map(
        |(blake3, rev_short, byte_len, media_type, storage, relpath, created_at_ms)| {
            Ok(BlobRecord {
                blob_ref: BlobRef {
                    blake3,
                    rev_short,
                    bytes: byte_len as u64,
                    media_type,
                },
                storage: BlobStorageKind::from_db_str(&storage)?,
                relpath,
                created_at_ms,
            })
        },
    )
    .transpose()
}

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
    tx.execute(
        "INSERT OR IGNORE INTO event_blob (event_id, blob_hash, purpose)
         SELECT ?1, hash, ?3 FROM blob WHERE hash = ?2",
        params![event_id, blob_hash, purpose],
    )?;
    Ok(())
}

pub fn link_event_blobs_in_tx(
    tx: &Transaction<'_>,
    event_id: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    if let Some(arr) = payload.get("output_refs").and_then(Value::as_array) {
        for item in arr {
            if let Some(hash) = item.get("blake3").and_then(Value::as_str) {
                let purpose = if item.get("media_type").and_then(Value::as_str)
                    == Some("application/json")
                {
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
        if let Some(hash) = out_ref
            .get("blake3")
            .and_then(Value::as_str)
            .or_else(|| out_ref.as_str())
        {
            link_event_blob_in_tx(tx, event_id, hash, "output")?;
        }
    }
    if let Some(meta_ref) = payload.get("output_meta_ref") {
        if let Some(hash) = meta_ref
            .get("blake3")
            .and_then(Value::as_str)
            .or_else(|| meta_ref.as_str())
        {
            link_event_blob_in_tx(tx, event_id, hash, "output_meta")?;
        }
    }
    if let Some(out_str) = payload.get("output").and_then(Value::as_str) {
        if out_str.trim_start().starts_with('{') {
            if let Ok(inner) = serde_json::from_str::<Value>(out_str) {
                if let Some(out_ref) = inner.get("output_ref") {
                    if let Some(hash) = out_ref
                        .get("blake3")
                        .and_then(Value::as_str)
                        .or_else(|| out_ref.as_str())
                    {
                        link_event_blob_in_tx(tx, event_id, hash, "output")?;
                    }
                }
                if let Some(meta_ref) = inner.get("output_meta_ref") {
                    if let Some(hash) = meta_ref
                        .get("blake3")
                        .and_then(Value::as_str)
                        .or_else(|| meta_ref.as_str())
                    {
                        link_event_blob_in_tx(tx, event_id, hash, "output_meta")?;
                    }
                }
            }
        }
    }
    Ok(())
}


fn now_ms_blobs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(std::time::Duration::ZERO)
        .as_millis() as i64
}

pub fn is_bare_blake3_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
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
            "INVALID_ARGUMENT: issue_evidence_handle requires non-empty session_id and blob_hash"
                .to_owned(),
        ));
    }
    let seq = HANDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = now_ms_blobs();
    let rand_bits = RandomState::new().build_hasher().finish();
    let pid = std::process::id();
    let digest = blake3::hash(
        format!("evh-nonce:{pid}:{now}:{seq}:{rand_bits}:{session_id}:{blob_hash}").as_bytes(),
    )
    .to_hex();
    let handle = format!("evh_{}", &digest[..24]);
    let source_tool = if meta.source_tool.trim().is_empty() {
        "bash"
    } else {
        meta.source_tool.trim()
    };
    tx.execute(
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
        .query_row(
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
            "PERMISSION_DENIED: evidence handle is not accessible in the current session"
                .to_owned(),
        ));
    };

    let captured_bytes_meta = usize::try_from(captured_bytes_i64.max(0)).unwrap_or(0);
    let handle_read_bytes = usize::try_from(handle_read_i64.max(0)).unwrap_or(0);

    // 2. Enforce per-handle and per-session cumulative read-back quotas.
    let is_exempt = matches!(
        source_tool.as_str(),
        RUN_CODE_OUTPUT_SOURCE | SUBAGENT_REPORT_SOURCE
    );
    let rem_quota = if is_exempt {
        usize::MAX
    } else {
        let session_read_i64: i64 = tx.query_row(
            "SELECT COALESCE(SUM(bytes_read), 0) FROM evidence_read_log WHERE session_id = ?1
               AND handle NOT IN (
                   SELECT handle FROM evidence_handle
                   WHERE session_id = ?1 AND source_tool IN (?2, ?3)
               )",
            params![session_id, RUN_CODE_OUTPUT_SOURCE, SUBAGENT_REPORT_SOURCE],
            |r| r.get(0),
        )?;
        let session_read_bytes = usize::try_from(session_read_i64.max(0)).unwrap_or(0);
        let max_handle = req
            .max_handle_bytes
            .unwrap_or(DEFAULT_MAX_HANDLE_READ_BYTES);
        let max_session = req
            .max_session_bytes
            .unwrap_or(DEFAULT_MAX_SESSION_EVIDENCE_READ_BYTES);
        let rem_handle = max_handle.saturating_sub(handle_read_bytes);
        let rem_session = max_session.saturating_sub(session_read_bytes);
        rem_handle.min(rem_session)
    };
    if rem_quota == 0 {
        return Err(StoreError::InvalidArgument(
            "QUOTA_EXCEEDED: evidence_slice cumulative read quota exhausted for this session/handle"
                .to_owned(),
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
        message: Some(
            "证据缺失：原始输出 Blob 不存在、已被清理或校验失败，无法从证据存储恢复"
                .to_owned(),
        ),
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
                .query_row(
                    "SELECT inline_data FROM blob WHERE hash = ?1",
                    params![&blob_hash],
                    |r| r.get(0),
                )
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
            "QUOTA_EXCEEDED: evidence_slice remaining read quota is smaller than the next UTF-8 character"
                .to_owned(),
        ));
    }

    // 7. Record read-back metering in handle table, read log, and meta summary.
    let now = now_ms_blobs();
    let caller = if req.caller.trim().is_empty() {
        "gateway"
    } else {
        req.caller.trim()
    };
    tx.execute(
        "UPDATE evidence_handle SET read_bytes = read_bytes + ?1 WHERE handle = ?2",
        params![i64::try_from(bytes_read).unwrap_or(i64::MAX), handle],
    )?;
    tx.execute(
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
    let (total_read_bytes, total_calls): (i64, i64) = tx.query_row(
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
    tx.execute(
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
    let now = now_ms_blobs();
    let caller = if caller.trim().is_empty() {
        "gateway"
    } else {
        caller.trim()
    };
    tx.execute(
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
    let (total_read_bytes, total_calls): (i64, i64) = tx.query_row(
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
    tx.execute(
        "INSERT INTO meta(key, value_json) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![format!("evidence_read_meter:{session_id}"), meter_val.to_string()],
    )?;
    Ok(())
}

pub fn read_evidence_slice_with_conn(
    conn: &Connection,
    root_dir: &Path,
    session_id: &str,
    blob_hash: &str,
    offset: usize,
    limit: Option<usize>,
) -> Result<EvidenceSlice, StoreError> {
    read_evidence_slice_core(conn, root_dir, session_id, blob_hash, offset, limit, None)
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
    let session_read_i64: i64 = tx.query_row(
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
            "QUOTA_EXCEEDED: evidence_slice cumulative read quota exhausted for this session"
                .to_owned(),
        ));
    }
    let slice = read_evidence_slice_core(
        tx,
        root_dir,
        session_id,
        blob_hash,
        offset,
        limit,
        Some(rem_session),
    )?;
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
        let mut stmt = conn.prepare(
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
        return Err(StoreError::NotFound {
            entity: "blob",
            id: blob_hash.to_owned(),
        });
    };
    let expected_len = usize::try_from(record.blob_ref.bytes).map_err(|_| {
        StoreError::InvalidArgument(format!("blob byte_len overflow for {blob_hash}"))
    })?;
    let (bytes, base) = match record.storage {
        BlobStorageKind::Evicted => {
            return Err(StoreError::NotFound {
                entity: "blob",
                id: blob_hash.to_owned(),
            });
        }
        BlobStorageKind::File => {
            let rel = record.relpath.as_deref().ok_or_else(|| {
                StoreError::InvalidArgument(format!("missing relpath for file blob {blob_hash}"))
            })?;
            let path = root_dir.join(rel);
            if !path.exists() {
                return Err(StoreError::NotFound {
                    entity: "blob_file",
                    id: blob_hash.to_owned(),
                });
            }
            evidence_window(&path, expected_len, blob_hash, EvidenceAnchor::Head, offset)?
                .ok_or_else(|| StoreError::InvalidArgument(format!(
                    "EVIDENCE_BLOB_CORRUPTED: disk blob '{blob_hash}' failed integrity check"
                )))?
        }
        BlobStorageKind::Inline => {
            let inline_data: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT inline_data FROM blob WHERE hash = ?1",
                    params![blob_hash],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            let Some(data) = inline_data else {
                return Err(StoreError::NotFound {
                    entity: "blob",
                    id: blob_hash.to_owned(),
                });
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
            "QUOTA_EXCEEDED: evidence_slice remaining read quota is smaller than the next UTF-8 character"
                .to_owned(),
        ));
    }
    let truncated =
        resolve_evidence_truncated(conn, root_dir, session_id, blob_hash, &event_ids)?;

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

// Files are content-addressed. Cache only page digests derived from a verified
// file, never access decisions or evidence bytes. Recheck the pages we serve
// even if a same-length overwrite did not advance the filesystem timestamp.
fn evidence_window(
    path: &Path, len: usize, hash: &str, anchor: EvidenceAnchor, offset: usize,
) -> std::io::Result<Option<(Vec<u8>, usize)>> {
    use std::collections::VecDeque;
    use std::io::{Read, Seek, SeekFrom};
    use std::sync::{Arc, Mutex};
    const PAGE: usize = 16 * 1024;
    type Key = (PathBuf, String, usize, SystemTime);
    type Pages = Arc<Vec<blake3::Hash>>;
    static VERIFIED: Mutex<VecDeque<(Key, Pages)>> = Mutex::new(VecDeque::new());

    let mut file = fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() != len as u64 { return Ok(None); }
    let key = meta.modified().ok().map(|time| (path.to_owned(), hash.to_owned(), len, time));
    let cached = key.as_ref().and_then(|key| {
        let cache = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
        cache.iter().find(|(k, _)| k == key).map(|(_, pages)| Arc::clone(pages))
    });
    let pages = if let Some(pages) = cached {
        pages
    } else {
        let mut hasher = blake3::Hasher::new();
        let mut digests = Vec::new();
        let mut buf = vec![0; PAGE];
        for start in (0..len).step_by(PAGE) {
            let chunk = &mut buf[..PAGE.min(len - start)];
            file.read_exact(chunk)?;
            hasher.update(chunk);
            digests.push(blake3::hash(chunk));
        }
        if hasher.finalize().to_hex().as_str() != hash { return Ok(None); }
        let pages = Arc::new(digests);
        if let Some(key) = key {
            let mut cache = VERIFIED.lock().unwrap_or_else(|e| e.into_inner());
            cache.truncate(15);
            cache.push_front((key, Arc::clone(&pages)));
        }
        pages
    };
    // Include enough bytes on both sides to snap UTF-8 boundaries.
    let (lo, hi) = match anchor {
        EvidenceAnchor::Head => (offset.min(len), offset.saturating_add(MAX_EVIDENCE_SLICE_BYTES)),
        EvidenceAnchor::Tail => {
            let end = len.saturating_sub(offset);
            (end.saturating_sub(MAX_EVIDENCE_SLICE_BYTES), end)
        }
    };
    let first = lo.saturating_sub(4) / PAGE;
    let base = first * PAGE;
    let end = hi.saturating_add(4).min(len).div_ceil(PAGE).saturating_mul(PAGE).min(len);
    file.seek(SeekFrom::Start(base as u64))?;
    let mut bytes = vec![0; end - base];
    file.read_exact(&mut bytes)?;
    for (i, chunk) in bytes.chunks(PAGE).enumerate() {
        if blake3::hash(chunk) != pages[first + i] { return Ok(None); }
    }
    Ok(Some((bytes, base)))
}

#[test]
fn evidence_windows_keep_absolute_offsets_and_check_cached_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evidence");
    let text = "甲😀乙".repeat(14_000);
    let hash = blake3::hash(text.as_bytes()).to_hex().to_string();
    fs::write(&path, &text).unwrap();
    for offset in [0, 16_384, 54_322, 100_000, text.len() - 1] {
        for anchor in [EvidenceAnchor::Head, EvidenceAnchor::Tail] {
            let (window, base) = evidence_window(&path, text.len(), &hash, anchor, offset).unwrap().unwrap();
            assert!(window.len() < text.len());
            let local = match anchor {
                EvidenceAnchor::Head => offset - base,
                EvidenceAnchor::Tail => offset - (text.len() - base - window.len()),
            };
            let (s,e,t,_,_) = slice_utf8_safe_anchored(&window,anchor,local,8192);
            let (a,b,expected,_,_) = slice_utf8_safe_anchored(text.as_bytes(),anchor,offset,8192);
            assert_eq!((s + base,e + base,t), (a,b,expected));
        }
    }
    fs::write(&path, vec![b'x'; text.len()]).unwrap();
    assert!(evidence_window(&path, text.len(), &hash, EvidenceAnchor::Head, 0).unwrap().is_none());
}

fn slice_utf8_safe(
    bytes: &[u8],
    offset: usize,
    effective_limit: usize,
) -> (usize, String, usize, bool) {
    let total_len = bytes.len();
    if total_len == 0 {
        return (0, String::new(), 0, true);
    }
    if let Ok(full_str) = std::str::from_utf8(bytes) {
        let mut start = offset.min(total_len);
        while start > 0 && !full_str.is_char_boundary(start) {
            start -= 1;
        }
        if effective_limit == 0 {
            return (start, String::new(), 0, start >= total_len);
        }
        let raw_end = start.saturating_add(effective_limit).min(total_len);
        let mut end = raw_end;
        while end > start && !full_str.is_char_boundary(end) {
            end -= 1;
        }
        let sub = &full_str[start..end];
        let len = end - start;
        let eof = end >= total_len;
        return (start, sub.to_owned(), len, eof);
    }
    let mut start = offset.min(total_len);
    let mut back = 0usize;
    while back < 3 && start > 0 && (bytes[start] & 0xC0) == 0x80 {
        start -= 1;
        back += 1;
    }
    if effective_limit == 0 {
        return (start, String::new(), 0, start >= total_len);
    }
    let tail = &bytes[start..];
    let len = utf8_safe_prefix_len(tail, effective_limit);
    let end = start + len;
    let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
    (start, text, len, end >= total_len)
}

fn extract_truncated_from_meta_json(
    meta: &Value,
    target_hash: &str,
    allow_unreferenced_sibling: bool,
) -> Option<bool> {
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
    let has_flag = obj.contains_key("truncated")
        || obj.contains_key("stdout_truncated")
        || obj.contains_key("stderr_truncated");
    if !has_flag {
        return None;
    }
    Some(
        obj.get("truncated").and_then(Value::as_bool).unwrap_or(false)
            || obj
                .get("stdout_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            || obj
                .get("stderr_truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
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
    let mut payload_stmt =
        conn.prepare_cached("SELECT payload_json FROM event WHERE event_id = ?1")?;
    for ev_id in event_ids {
        if let Some(raw_payload) = payload_stmt
            .query_row(params![ev_id], |r| r.get::<_, String>(0))
            .optional()?
        {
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

fn slice_utf8_safe_anchored(
    bytes: &[u8],
    anchor: EvidenceAnchor,
    offset: usize,
    effective_limit: usize,
) -> (usize, usize, String, bool, usize) {
    let total_len = bytes.len();
    if total_len == 0 {
        return (0, 0, String::new(), false, 0);
    }
    match anchor {
        EvidenceAnchor::Head => {
            if let Ok(full_str) = std::str::from_utf8(bytes) {
                let mut start = offset.min(total_len);
                while start > 0 && !full_str.is_char_boundary(start) {
                    start -= 1;
                }
                if effective_limit == 0 {
                    return (start, start, String::new(), start < total_len, start);
                }
                let raw_end = start.saturating_add(effective_limit).min(total_len);
                let mut end = raw_end;
                while end > start && !full_str.is_char_boundary(end) {
                    end -= 1;
                }
                let sub = &full_str[start..end];
                return (start, end, sub.to_owned(), end < total_len, end);
            }
            let mut start = offset.min(total_len);
            let mut back = 0usize;
            while back < 3 && start > 0 && (bytes[start] & 0xC0) == 0x80 {
                start -= 1;
                back += 1;
            }
            if effective_limit == 0 {
                return (start, start, String::new(), start < total_len, start);
            }
            let tail = &bytes[start..];
            let len = utf8_safe_prefix_len(tail, effective_limit);
            let end = start + len;
            let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
            (start, end, text, end < total_len, end)
        }
        EvidenceAnchor::Tail => {
            if let Ok(full_str) = std::str::from_utf8(bytes) {
                let mut end = total_len.saturating_sub(offset);
                while end > 0 && !full_str.is_char_boundary(end) {
                    end -= 1;
                }
                if effective_limit == 0 {
                    return (end, end, String::new(), end > 0, total_len - end);
                }
                let raw_start = end.saturating_sub(effective_limit);
                let mut start = raw_start;
                while start < end && !full_str.is_char_boundary(start) {
                    start += 1;
                }
                let sub = &full_str[start..end];
                return (start, end, sub.to_owned(), start > 0, total_len - start);
            }
            let mut end = total_len.saturating_sub(offset);
            let mut back = 0usize;
            while back < 3 && end > 0 && end < total_len && (bytes[end] & 0xC0) == 0x80 {
                end -= 1;
                back += 1;
            }
            if effective_limit == 0 {
                return (end, end, String::new(), end > 0, total_len - end);
            }
            let mut start = end.saturating_sub(effective_limit);
            let mut fwd = 0usize;
            while fwd < 3 && start < end && (bytes[start] & 0xC0) == 0x80 {
                start += 1;
                fwd += 1;
            }
            let text = String::from_utf8_lossy(&bytes[start..end]).into_owned();
            (start, end, text, start > 0, total_len - start)
        }
    }
}

fn utf8_safe_prefix_len(buf: &[u8], max_len: usize) -> usize {
    if buf.is_empty() || max_len == 0 {
        return 0;
    }
    let end = buf.len().min(max_len);
    let mut back = 0usize;
    while back < 3 && back + 1 <= end {
        let idx = end - 1 - back;
        if (buf[idx] & 0xC0) == 0x80 {
            back += 1;
        } else {
            break;
        }
    }
    let lead_idx = end - 1 - back;
    if (buf[lead_idx] & 0xC0) == 0x80 {
        return end;
    }
    let b = buf[lead_idx];
    let expected_len = if b < 0x80 {
        1
    } else if (0xC2..=0xDF).contains(&b) {
        2
    } else if (0xE0..=0xEF).contains(&b) {
        3
    } else if (0xF0..=0xF4).contains(&b) {
        4
    } else {
        1
    };
    if lead_idx + expected_len <= end {
        end
    } else {
        lead_idx
    }
}

#[cfg(windows)]
pub(crate) fn available_disk_bytes(path: &Path) -> Result<u64, StoreError> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free: u64 = 0;
    // SAFETY: wide is null-terminated UTF-16 and output pointers are valid stack locals.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_available,
            &mut total_bytes,
            &mut total_free,
        )
    };
    if ok == 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    Ok(free_available)
}

#[cfg(unix)]
pub(crate) fn available_disk_bytes(path: &Path) -> Result<u64, StoreError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        StoreError::InvalidArgument("path contains interior NUL byte".to_owned())
    })?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is NUL-terminated and stat is valid stack memory.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(StoreError::Io(std::io::Error::last_os_error()));
    }
    let avail = (stat.f_bavail as u128).saturating_mul(stat.f_frsize as u128);
    Ok(avail.min(u64::MAX as u128) as u64)
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn available_disk_bytes(_path: &Path) -> Result<u64, StoreError> {
    Ok(u64::MAX)
}