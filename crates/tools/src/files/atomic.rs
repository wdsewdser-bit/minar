//! Replaces or removes a file in one step, and only if it is still the same.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use harness_types::RejectionCode;
use serde_json::json;

use super::{compute_blake3, file_step, is_absent};
use crate::ToolsError;

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

type PathWriteLocks = Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>;

static PATH_WRITE_LOCKS: LazyLock<PathWriteLocks> = LazyLock::new(Mutex::default);

fn canonical_lock_parent(path: &Path) -> io::Result<PathBuf> {
    let path = if path.as_os_str().is_empty() { Path::new(".") } else { path };
    match fs::canonicalize(path) {
        Err(error) if is_absent(&error) => match (path.parent(), path.file_name()) {
            (Some(parent), Some(leaf)) => Ok(canonical_lock_parent(parent)?.join(leaf)),
            _ => Err(error),
        },
        result => result,
    }
}

/// Take this lock across a pathname's revision check and mutation. Do not nest it
/// around helpers such as atomic_write_bytes_cas that already take the same lock.
pub fn file_write_lock(path: &Path) -> Result<Arc<Mutex<()>>, ToolsError> {
    let parent = path
        .parent()
        .ok_or_else(|| ToolsError::InvalidArgument(format!("path {} has no parent directory", path.display())))?;
    let key = canonical_lock_parent(parent)?.join(
        path.file_name()
            .ok_or_else(|| ToolsError::InvalidArgument(format!("path {} has no file name", path.display())))?,
    );
    #[cfg(windows)]
    let key = PathBuf::from(key.to_string_lossy().to_lowercase());
    let mut locks = PATH_WRITE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| lock.strong_count() != 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    Ok(lock)
}

/// Atomically write bytes to disk (used by internal rollback after external-modification check).
pub fn atomic_write_bytes(abs_path: &Path, bytes: &[u8]) -> Result<(), ToolsError> {
    atomic_write_bytes_inner(abs_path, None, false, bytes)
}

/// Atomic write with unconditional pre-rename CAS re-check against the sampled pre-write snapshot.
pub fn atomic_write_bytes_cas(
    abs_path: &Path,
    expected_before_blake3: Option<&str>,
    bytes: &[u8],
) -> Result<(), ToolsError> {
    atomic_write_bytes_inner(abs_path, expected_before_blake3, true, bytes)
}

fn check_atomic_replacement(abs_path: &Path, expected_blake3: &str) -> Result<fs::Metadata, ToolsError> {
    let meta = fs::symlink_metadata(abs_path).map_err(|_| {
        ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!("target {} disappeared before atomic rename", abs_path.display()),
            json!({ "path": abs_path.display().to_string(), "expected_blake3": expected_blake3 }),
        )
    })?;
    if !meta.is_file() || meta.is_symlink() {
        return Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!("target {} is no longer a regular file before rename", abs_path.display()),
            json!({ "path": abs_path.display().to_string(), "expected_blake3": expected_blake3 }),
        ));
    }
    let disk = fs::read(abs_path)?;
    let (disk_full, disk_short) = compute_blake3(&disk);
    if disk_full != expected_blake3 {
        return Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!(
                "external modification detected before rename on {}: expected {}, found {}",
                abs_path.display(),
                &expected_blake3[..8.min(expected_blake3.len())],
                disk_short
            ),
            json!({
                "path": abs_path.display().to_string(),
                "expected_blake3": expected_blake3,
                "actual_rev_short": disk_short,
                "actual_blake3": disk_full,
            }),
        ));
    }
    Ok(meta)
}

const TEMP_PREFIX: &str = ".harness-tmp-";

/// A process that is killed between the write of the temporary file and the rename leaves that file in the project of
/// the user. The first write into a directory removes the old ones.
fn remove_abandoned_temp_files(dir: &Path) {
    static SEEN: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);
    if !SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(dir.to_owned()) {
        return;
    }
    let is_old = |meta: fs::Metadata| {
        let age = meta.modified().ok().and_then(|at| at.elapsed().ok());
        meta.is_file() && age.is_some_and(|age| age > Duration::from_secs(60 * 60))
    };
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let is_temp = entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX);
        if is_temp && entry.metadata().is_ok_and(is_old) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Whether the file has this content; without a hash, whether there is no file.
fn has_content(abs_path: &Path, blake3: Option<&str>) -> bool {
    match (fs::read(abs_path), blake3) {
        (Ok(bytes), Some(expected)) => compute_blake3(&bytes).0 == expected,
        (Err(err), None) => err.kind() == io::ErrorKind::NotFound,
        _ => false,
    }
}

fn atomic_write_bytes_inner(
    abs_path: &Path,
    expected_before_blake3: Option<&str>,
    verify_cas: bool,
    bytes: &[u8],
) -> Result<(), ToolsError> {
    // A same-byte replacement still needs the on-disk CAS, but need not touch the inode.
    #[cfg(unix)]
    if let (true, Some(expected)) = (verify_cas, expected_before_blake3) {
        if blake3::hash(bytes).to_hex().as_str() == expected {
            file_step("before_atomic_path_lock");
            let lock = file_write_lock(abs_path)?;
            let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            check_atomic_replacement(abs_path, expected)?;
            return Ok(());
        }
    }

    let parent = abs_path
        .parent()
        .ok_or_else(|| ToolsError::InvalidArgument(format!("path {} has no parent directory", abs_path.display())))?;
    fs::create_dir_all(parent)?;
    remove_abandoned_temp_files(parent);

    let pid = std::process::id();
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = abs_path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!("{TEMP_PREFIX}{file_name}-{pid}-{seq}"));
    #[cfg(unix)]
    let replacing = expected_before_blake3.is_some()
        || (!verify_cas && fs::symlink_metadata(abs_path).is_ok_and(|meta| meta.is_file()));

    let write_res = (|| -> Result<(), ToolsError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if replacing {
            // Don't expose private file contents through the temporary path before applying its mode.
            options.mode(0o600);
        }
        let mut f = options.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
        #[cfg(not(unix))]
        drop(f);

        // Different gateways share the check-and-rename critical section for this path.
        file_step("before_atomic_path_lock");
        let lock = file_write_lock(abs_path)?;
        let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        // Unconditionally re-verify disk state matches expected_before_blake3 right before rename.
        let _existing = match (verify_cas, expected_before_blake3) {
            (true, Some(expected)) => Some(check_atomic_replacement(abs_path, expected)?),
            (true, None) => {
                if fs::symlink_metadata(abs_path).is_ok() {
                    return Err(ToolsError::rejected(
                        RejectionCode::StaleRevision,
                        format!("target {} was created externally before atomic rename", abs_path.display()),
                        json!({ "path": abs_path.display().to_string() }),
                    ));
                }
                None
            }
            (false, _) => None,
        };

        #[cfg(unix)]
        {
            if replacing {
                let existing = if verify_cas {
                    _existing
                } else {
                    // Rollback has already checked the live file against the journal.
                    Some(fs::symlink_metadata(abs_path)?).filter(fs::Metadata::is_file)
                };
                if let Some(meta) = existing {
                    // Keep rwx bits; changed bytes must not inherit setuid/setgid/sticky bits.
                    let mode = meta.permissions().mode() & 0o777;
                    f.set_permissions(fs::Permissions::from_mode(mode))?;
                }
            }
            drop(f);
        }
        file_step("before_atomic_rename");
        harness_process::retry_while_held(|| fs::rename(&tmp_path, abs_path)).map_err(|err| {
            // A failed rename leaves the file that the check above has seen. Anything else is not known to be safe.
            if !verify_cas || has_content(abs_path, expected_before_blake3) {
                return ToolsError::Io(err);
            }
            ToolsError::rejected(
                RejectionCode::OperationUncertain,
                err.to_string(),
                json!({ "path": abs_path.display().to_string() }),
            )
        })
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Gives a file that a move wrote anew the read, write and execute bits of the old one.
pub(crate) fn copy_mode(from: &Path, to: &Path) -> Result<(), ToolsError> {
    #[cfg(unix)]
    fs::set_permissions(to, fs::Permissions::from_mode(fs::metadata(from)?.permissions().mode() & 0o777))?;
    // On Windows a file has the rights of its directory.
    #[cfg(not(unix))]
    let _ = (from, to);
    Ok(())
}

/// Remove a file on disk if it exists.
pub fn atomic_remove_file(abs_path: &Path) -> Result<(), ToolsError> {
    match harness_process::retry_while_held(|| fs::remove_file(abs_path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(ToolsError::Io(err)),
    }
}

/// Remove a regular non-symlink file under `file_write_lock` with pre-delete BLAKE3 CAS verification.
pub(crate) fn atomic_remove_file_cas(abs_path: &Path, expected_before_blake3: &str) -> Result<(), ToolsError> {
    file_step("before_atomic_path_lock");
    let lock = file_write_lock(abs_path)?;
    let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    check_atomic_replacement(abs_path, expected_before_blake3)?;
    file_step("before_atomic_remove");
    match harness_process::retry_while_held(|| fs::remove_file(abs_path)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(ToolsError::rejected(
            RejectionCode::StaleRevision,
            format!("target {} disappeared before atomic delete", abs_path.display()),
            json!({ "path": abs_path.display().to_string(), "expected_blake3": expected_before_blake3 }),
        )),
        Err(err) => Err(ToolsError::Io(err)),
    }
}
