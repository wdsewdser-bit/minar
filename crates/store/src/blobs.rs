use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use harness_types::BlobRef;
use rusqlite::{params, Connection, OptionalExtension, Transaction};

use crate::StoreError;

pub const INLINE_BLOB_THRESHOLD: usize = 32 * 1024;
pub const DEFAULT_FAIL_CLOSED_FREE_BYTES: u64 = 1024 * 1024 * 1024;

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

pub fn put_blob_in_tx(
    tx: &Transaction<'_>,
    root_dir: &Path,
    bytes: &[u8],
    media_type: &str,
    now_ms: i64,
) -> Result<BlobRef, StoreError> {
    let mut created = Vec::new();
    put_blob_in_tx_with_budget(
        tx,
        root_dir,
        bytes,
        media_type,
        now_ms,
        DiskSpaceBudget::default(),
        &mut created,
    )
}

pub(crate) fn put_blob_in_tx_with_budget(
    tx: &Transaction<'_>,
    root_dir: &Path,
    bytes: &[u8],
    media_type: &str,
    now_ms: i64,
    budget: DiskSpaceBudget,
    created_files: &mut Vec<PathBuf>,
) -> Result<BlobRef, StoreError> {
    if bytes.len() > INLINE_BLOB_THRESHOLD {
        let available = match budget.simulated_free_bytes {
            Some(v) => v,
            None => available_disk_bytes(root_dir)?,
        };
        let required = bytes.len() as u64;
        if available < budget.fail_closed_free_bytes
            || required > available
            || available - required < budget.fail_closed_free_bytes
        {
            return Err(StoreError::StorageFull {
                available_bytes: available,
                required_bytes: required,
            });
        }
    }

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
            "inline" if bytes.len() <= INLINE_BLOB_THRESHOLD => return Ok(blob_ref),
            "file" => {
                if let Some(rel) = relpath {
                    let path = root_dir.join(&rel);
                    if fs::metadata(&path)
                        .map(|m| m.is_file() && m.len() == bytes.len() as u64)
                        .unwrap_or(false)
                    {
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

        let existed_before = final_path.exists();
        let valid_existing = if existed_before {
            match fs::metadata(&final_path) {
                Ok(meta) if meta.is_file() && meta.len() == bytes.len() as u64 => {
                    match fs::read(&final_path) {
                        Ok(disk_bytes) => {
                            blake3::hash(&disk_bytes).to_hex().as_str() == blob_ref.blake3
                        }
                        Err(_) => false,
                    }
                }
                _ => false,
            }
        } else {
            false
        };

        if !valid_existing {
            write_atomic_blob_file(&blobs_dir, &final_path, &blob_ref.blake3, bytes)?;
            if !existed_before {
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
    }

    Ok(blob_ref)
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
