//! Blobs: content named by its BLAKE3 hash. Small ones live in the database, large ones in a file.

use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::{clock, BlobRef};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::cached_sql::CachedSql;
use crate::disk_space::{check_disk_space_budget, DiskSpaceBudget};
use crate::event_links::link_event_blob_in_tx;
use crate::writer::Store;
use crate::StoreError;

pub use crate::disk_space::DEFAULT_FAIL_CLOSED_FREE_BYTES;

pub const INLINE_BLOB_THRESHOLD: usize = 32 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
            other => Err(StoreError::InvalidArgument(format!("unknown blob storage kind: {other}"))),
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
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub(crate) fn disarm(&mut self) {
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

fn has_expected_file_len(path: &Path, expected_len: usize) -> bool {
    fs::metadata(path).map(|meta| meta.is_file() && meta.len() == expected_len as u64).unwrap_or(false)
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
        return Ok(StagedBlob::Inline { blob_ref, bytes: bytes.to_vec() });
    }

    check_disk_space_budget(root_dir, bytes.len() as u64, budget)?;
    let blobs_dir = root_dir.join("blobs");
    fs::create_dir_all(&blobs_dir)?;
    let final_path = blobs_dir.join(&blob_ref.blake3);

    if fs::metadata(&final_path).is_ok() && is_valid_disk_blob(&final_path, bytes.len(), &blob_ref.blake3) {
        return Ok(StagedBlob::File { blob_ref, staged_tmp: None, fallback_bytes: Some(bytes.to_vec()) });
    }

    let tmp_path = write_staged_tmp_file(&blobs_dir, &blob_ref.blake3, bytes)?;
    Ok(StagedBlob::File { blob_ref, staged_tmp: Some(StagedTmpFile::new(tmp_path)), fallback_bytes: None })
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
                .query_row_cached("SELECT storage FROM blob WHERE hash = ?1", params![blob_ref.blake3], |row| {
                    row.get(0)
                })
                .optional()?;
            if existing.as_deref() == Some("inline") {
                return Ok(blob_ref);
            }
            upsert_inline_blob(tx, &blob_ref, &bytes, now_ms)?;
            Ok(blob_ref)
        }
        StagedBlob::File { blob_ref, mut staged_tmp, fallback_bytes } => {
            let relpath = format!("blobs/{}", blob_ref.blake3);
            let final_path = root_dir.join(&relpath);
            let existing: Option<(String, Option<String>)> = tx
                .query_row_cached(
                    "SELECT storage, relpath FROM blob WHERE hash = ?1",
                    params![blob_ref.blake3],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let had_file_row = matches!(existing.as_ref(), Some((s, Some(r))) if s == "file" && r == &relpath);

            if let Some(mut tmp) = staged_tmp.take() {
                let tmp_path = tmp.path().expect("staged tmp path").to_path_buf();
                let renamed = match fs::rename(&tmp_path, &final_path) {
                    Ok(()) => {
                        tmp.disarm();
                        true
                    }
                    Err(err) if final_path.exists() => {
                        drop(tmp);
                        if is_valid_disk_blob(&final_path, blob_ref.bytes as usize, &blob_ref.blake3) {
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
                let bytes = fallback_bytes
                    .as_deref()
                    .ok_or_else(|| StoreError::NotFound { entity: "blob_file", id: blob_ref.blake3.clone() })?;
                let blobs_dir = root_dir.join("blobs");
                fs::create_dir_all(&blobs_dir)?;
                write_atomic_blob_file(&blobs_dir, &final_path, &blob_ref.blake3, bytes)?;
                if !had_file_row {
                    created_files.push(final_path);
                }
            }

            upsert_file_blob(tx, &blob_ref, &relpath, now_ms)?;
            Ok(blob_ref)
        }
    }
}

fn upsert_inline_blob(tx: &Transaction<'_>, blob: &BlobRef, bytes: &[u8], now_ms: i64) -> Result<(), StoreError> {
    tx.execute_cached(
        "INSERT INTO blob (hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, 'inline', ?5, NULL, ?6)
         ON CONFLICT(hash) DO UPDATE SET storage='inline', inline_data=excluded.inline_data, relpath=NULL",
        params![blob.blake3, blob.rev_short, blob.bytes as i64, blob.media_type, bytes, now_ms],
    )?;
    Ok(())
}

fn upsert_file_blob(tx: &Transaction<'_>, blob: &BlobRef, relpath: &str, now_ms: i64) -> Result<(), StoreError> {
    tx.execute_cached(
        "INSERT INTO blob (hash, rev_short, byte_len, media_type, storage, inline_data, relpath, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, 'file', NULL, ?5, ?6)
         ON CONFLICT(hash) DO UPDATE SET storage='file', inline_data=NULL, relpath=excluded.relpath",
        params![blob.blake3, blob.rev_short, blob.bytes as i64, blob.media_type, relpath, now_ms],
    )?;
    Ok(())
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
        .query_row_cached("SELECT storage, relpath FROM blob WHERE hash = ?1", params![blob_ref.blake3], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;

    if bytes.len() <= INLINE_BLOB_THRESHOLD {
        if matches!(existing.as_ref(), Some((s, _)) if s == "inline") {
            return Ok(blob_ref);
        }
        upsert_inline_blob(tx, &blob_ref, bytes, now_ms)?;
        return Ok(blob_ref);
    }

    let relpath = format!("blobs/{}", blob_ref.blake3);
    let blobs_dir = root_dir.join("blobs");
    let final_path = root_dir.join(&relpath);
    let had_file_row = matches!(existing.as_ref(), Some((s, Some(r))) if s == "file" && r == &relpath);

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
        write_atomic_blob_file(&blobs_dir, &final_path, &blob_ref.blake3, bytes)?;
        if !had_file_row {
            created_files.push(final_path);
        }
    }

    if !had_file_row {
        upsert_file_blob(tx, &blob_ref, &relpath, now_ms)?;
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

/// Writes the bytes through to the disk: the row that names the file can survive a power loss, so the file must too.
fn write_staged_tmp_file(blobs_dir: &Path, blake3_hex: &str, bytes: &[u8]) -> Result<PathBuf, StoreError> {
    let tmp_path = create_unique_tmp_path(blobs_dir, blake3_hex)?;
    let write_result = (|| -> Result<(), StoreError> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(tmp_path)
}

fn write_atomic_blob_file(
    blobs_dir: &Path,
    final_path: &Path,
    blake3_hex: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let tmp_path = write_staged_tmp_file(blobs_dir, blake3_hex, bytes)?;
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
    Err(StoreError::InvalidArgument("failed to allocate unique temporary blob file".to_owned()))
}

/// Where the content of a blob is kept.
pub(crate) enum BlobContent {
    /// No such blob, or its content was evicted.
    Absent,
    Inline(Vec<u8>),
    /// A file, by its path below the store directory.
    File(String),
}

pub(crate) fn find_blob(conn: &Connection, hash: &str) -> Result<BlobContent, StoreError> {
    let row: Option<(String, Option<Vec<u8>>, Option<String>)> = conn
        .query_row_cached("SELECT storage, inline_data, relpath FROM blob WHERE hash = ?1", params![hash], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let Some((storage, inline_data, relpath)) = row else {
        return Ok(BlobContent::Absent);
    };
    match storage.as_str() {
        "inline" => Ok(inline_data.map_or(BlobContent::Absent, BlobContent::Inline)),
        "file" => relpath
            .map(BlobContent::File)
            .ok_or_else(|| StoreError::InvalidArgument(format!("missing relpath for file blob {hash}"))),
        "evicted" => Ok(BlobContent::Absent),
        other => Err(StoreError::InvalidArgument(format!("unknown blob storage kind: {other}"))),
    }
}

pub fn get_blob_with_conn(conn: &Connection, root_dir: &Path, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
    match find_blob(conn, hash)? {
        BlobContent::Absent => Ok(None),
        BlobContent::Inline(bytes) => Ok(Some(bytes)),
        BlobContent::File(relpath) => Ok(Some(fs::read(root_dir.join(relpath))?)),
    }
}

/// The path of a blob file, or nothing if it is missing or leads out of the blob directory.
pub(crate) fn path_inside_blobs(root_dir: &Path, relpath: &str) -> Option<PathBuf> {
    let root = root_dir.canonicalize().ok()?;
    let blobs = root_dir.join("blobs").canonicalize().ok()?;
    let path = root_dir.join(relpath).canonicalize().ok()?;
    (blobs.starts_with(&root) && path.starts_with(&blobs) && path.is_file()).then_some(path)
}

/// Read an immutable reference under a strict allocation cap. Treat a stale,
/// corrupt, evicted or unreadable body as unavailable; never load an oversized
/// file just to discover that its length no longer matches the database.
/// The media type is not compared: equal bytes share one row, which keeps the type of whoever stored them first.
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
         FROM blob WHERE hash=?1 AND byte_len=?2
           AND (storage='inline' OR (storage='file' AND relpath='blobs/'||hash))",
    )?;
    let mut rows = stmt.query(params![hash, reference.bytes])?;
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
    Ok((bytes.len() as u64 == reference.bytes && blake3::hash(&bytes).to_hex().as_str() == hash).then_some(bytes))
}

pub fn get_blob_meta_with_conn(conn: &Connection, hash: &str) -> Result<Option<BlobRecord>, StoreError> {
    let row: Option<(String, String, i64, String, String, Option<String>, i64)> = conn
        .query_row_cached(
            "SELECT hash, rev_short, byte_len, media_type, storage, relpath, created_at_ms
             FROM blob WHERE hash = ?1",
            params![hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .optional()?;

    row.map(|(blake3, rev_short, byte_len, media_type, storage, relpath, created_at_ms)| {
        Ok(BlobRecord {
            blob_ref: BlobRef { blake3, rev_short, bytes: byte_len as u64, media_type },
            storage: BlobStorageKind::from_db_str(&storage)?,
            relpath,
            created_at_ms,
        })
    })
    .transpose()
}

pub fn is_bare_blake3_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Store {
    pub fn put_blob(&self, bytes: &[u8], media_type: impl Into<String>) -> Result<BlobRef, StoreError> {
        self.ensure_writable()?;
        let media_type = media_type.into();
        let now_ms = clock::now_ms();
        let staged = stage_blob_outside_tx(self.root_dir(), bytes, &media_type, self.disk_budget())?;
        self.write_with_config(move |tx, cfg, created| {
            commit_staged_blob_in_tx(tx, &cfg.root_dir, staged, now_ms, created)
        })
    }

    pub fn get_blob(&self, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        // Only the row is read on a pooled connection. The file is read after the connection is back, so that a
        // slow disk does not use up the pool.
        let root_dir = self.root_dir();
        let result = match self.read_with(|conn| find_blob(conn, hash))? {
            BlobContent::Absent => Ok(None),
            BlobContent::Inline(bytes) => Ok(Some(bytes)),
            // A supplied database must not redirect offline replay to arbitrary local files.
            BlobContent::File(relpath) if self.is_offline() => {
                path_inside_blobs(root_dir, &relpath).map(|path| Ok(fs::read(path)?)).transpose()
            }
            BlobContent::File(relpath) => Ok(Some(fs::read(root_dir.join(relpath))?)),
        };
        if self.is_offline() && matches!(&result, Ok(None)) {
            self.count_missing_offline_blob();
        }
        result
    }

    pub fn get_blob_meta(&self, hash: &str) -> Result<Option<BlobRecord>, StoreError> {
        self.read_with(|conn| get_blob_meta_with_conn(conn, hash))
    }

    pub fn link_event_blob(&self, event_id: &str, blob_hash: &str, purpose: &str) -> Result<(), StoreError> {
        let ev = event_id.to_owned();
        let hash = blob_hash.to_owned();
        let purp = purpose.to_owned();
        self.write_with(move |tx, _| link_event_blob_in_tx(tx, &ev, &hash, &purp))
    }
}
