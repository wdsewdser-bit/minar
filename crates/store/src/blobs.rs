use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::BlobRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::StoreError;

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

pub fn put_blob_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    bytes: &[u8],
    media_type: &str,
    now_ms: i64,
) -> Result<BlobRef, StoreError> {
    let blob_ref = BlobRef::from_bytes(bytes, media_type);

    let existing: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT storage, relpath FROM blob WHERE hash = ?1",
            params![blob_ref.blake3],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    if let Some((storage, relpath)) = existing {
        match storage.as_str() {
            "inline" => return Ok(blob_ref),
            "file" => {
                if let Some(rel) = relpath {
                    if root_dir.join(&rel).exists() {
                        return Ok(blob_ref);
                    }
                }
            }
            "evicted" => {}
            _ => {}
        }
    }

    if bytes.len() <= INLINE_BLOB_THRESHOLD {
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
    } else {
        let relpath = format!("blobs/{}", blob_ref.blake3);
        let blobs_dir = root_dir.join("blobs");
        fs::create_dir_all(&blobs_dir)?;
        let final_path = root_dir.join(&relpath);

        if !final_path.exists() {
            write_atomic_blob_file(&blobs_dir, &final_path, &blob_ref.blake3, bytes)?;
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
    }

    Ok(blob_ref)
}

fn write_atomic_blob_file(
    blobs_dir: &Path,
    final_path: &Path,
    blake3_hex: &str,
    bytes: &[u8],
) -> Result<(), StoreError> {
    let tmp_path = create_unique_tmp_path(blobs_dir, blake3_hex)?;
    let write_result = (|| -> Result<(), StoreError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);

        match fs::rename(&tmp_path, final_path) {
            Ok(()) => Ok(()),
            Err(err) if final_path.exists() => {
                let _ = fs::remove_file(&tmp_path);
                let meta = fs::metadata(final_path)?;
                if meta.len() == bytes.len() as u64 {
                    Ok(())
                } else {
                    Err(StoreError::Io(err))
                }
            }
            Err(err) => Err(StoreError::Io(err)),
        }
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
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
