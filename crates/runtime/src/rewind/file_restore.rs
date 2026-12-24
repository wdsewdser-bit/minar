//! Puts files back to their state before the rejected changes, and undoes that if the store refuses the commit.
//! Every path is compared with the change journal first: a file that somebody else changed is reported and never
//! overwritten.

use super::*;

/// A regular file as it is on disk right now.
pub(super) struct DiskFile {
    pub(super) blake3: String,
    bytes: Vec<u8>,
}

/// Why the content at a path cannot be compared with the journal.
pub(super) enum DiskProblem {
    NotAFile(&'static str),
    Metadata(std::io::Error),
    Read(std::io::Error),
}

/// The file at `path`, or None if nothing is there.
pub(super) fn read_regular_file(path: &Path) -> Result<Option<DiskFile>, DiskProblem> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(DiskProblem::Metadata(err)),
    };
    if is_reparse_or_symlink(&meta) {
        return Err(DiskProblem::NotAFile("target on disk was replaced by a symlink or reparse point"));
    }
    if meta.is_dir() {
        return Err(DiskProblem::NotAFile("target on disk was replaced by a directory"));
    }
    if !meta.is_file() {
        return Err(DiskProblem::NotAFile("target on disk is not a regular file"));
    }
    let bytes = fs::read(path).map_err(DiskProblem::Read)?;
    Ok(Some(DiskFile { blake3: blake3::hash(&bytes).to_hex().to_string(), bytes }))
}

pub(super) fn prepare_file_restores(
    store: &Store,
    workspace_root: &Path,
    records: &[FileChangeRecord],
) -> Result<(Vec<PreparedFileRestore>, Vec<FileRestoreConflict>), RuntimeError> {
    // Sorted by path, so that the report always lists the paths in the same order.
    let mut applied: BTreeMap<&str, Vec<&FileChangeRecord>> = BTreeMap::new();
    let mut unsettled: BTreeMap<&str, &FileChangeRecord> = BTreeMap::new();
    for record in records {
        if record.phase == "applied" {
            applied.entry(&record.path_key).or_default().push(record);
        } else {
            unsettled.insert(&record.path_key, record);
        }
    }

    let mut conflicts: Vec<_> = unsettled.values().map(|last| unsettled_conflict(last)).collect();
    let mut prepared = Vec::new();
    for (path_key, mut changes) in applied {
        if unsettled.contains_key(path_key) {
            continue;
        }
        changes.sort_by(|a, b| a.prepared_gseq.cmp(&b.prepared_gseq).then_with(|| a.id.cmp(&b.id)));
        match check_path(workspace_root, &changes) {
            Ok((abs_path, disk)) => prepared.push(prepare_path(store, &changes, abs_path, disk)?),
            Err(conflict) => conflicts.push(conflict),
        }
    }
    Ok((prepared, conflicts))
}

/// Nobody knows what a change that never reached "applied" left on disk.
fn unsettled_conflict(last: &FileChangeRecord) -> FileRestoreConflict {
    let reason =
        format!("file_change '{}' is in phase '{}' (not applied); refusing blind overwrite", last.id, last.phase);
    let conflict = journal_conflict(last, None, reason);
    if last.phase == "uncertain" {
        FileRestoreConflict { code: RejectionCode::OperationUncertain, ..conflict }
    } else {
        conflict
    }
}

fn journal_conflict(
    last: &FileChangeRecord,
    actual_disk_blake3: Option<String>,
    reason: impl Into<String>,
) -> FileRestoreConflict {
    FileRestoreConflict {
        change_id: last.id.clone(),
        path_display: last.path_display.clone(),
        path_key: last.path_key.clone(),
        expected_after_blake3: last.after_blake3.clone(),
        actual_disk_blake3,
        reason: reason.into(),
        code: RejectionCode::RestoreExternalModified,
    }
}

/// Where the file is and what is on disk, if that is still what the last of `changes` (oldest first) left there.
fn check_path(
    workspace_root: &Path,
    changes: &[&FileChangeRecord],
) -> Result<(PathBuf, Option<DiskFile>), FileRestoreConflict> {
    let last = changes[changes.len() - 1];
    if let Some(pair) = changes
        .windows(2)
        .find(|pair| pair[0].after_exists != pair[1].before_exists || pair[0].after_blake3 != pair[1].before_blake3)
    {
        let reason =
            format!("discontinuous file change journal between {} and {}; refusing overwrite", pair[0].id, pair[1].id);
        return Err(journal_conflict(last, None, reason));
    }
    let abs_path = match resolve_workspace_path(workspace_root, &last.path_display) {
        Ok(path) => path.abs,
        Err(err) => return Err(journal_conflict(last, None, format!("unsafe or unresolvable restore path: {err}"))),
    };
    let disk = read_regular_file(&abs_path).map_err(|problem| {
        let reason = match problem {
            DiskProblem::NotAFile(what) => what.to_owned(),
            DiskProblem::Metadata(err) => format!("failed to inspect disk metadata: {err}"),
            DiskProblem::Read(err) => format!("failed to read disk file: {err}"),
        };
        journal_conflict(last, None, reason)
    })?;
    match &disk {
        Some(file) if !last.after_exists => Err(FileRestoreConflict {
            expected_after_blake3: None,
            ..journal_conflict(
                last,
                Some(file.blake3.clone()),
                "file was deleted by agent but recreated externally on disk",
            )
        }),
        Some(file) if last.after_blake3.as_deref() != Some(file.blake3.as_str()) => Err(journal_conflict(
            last,
            Some(file.blake3.clone()),
            "external modification detected: disk BLAKE3 differs from recorded after_blake3",
        )),
        None if last.after_exists => {
            Err(journal_conflict(last, None, "external deletion detected: expected file on disk is missing"))
        }
        _ => Ok((abs_path, disk)),
    }
}

fn prepare_path(
    store: &Store,
    changes: &[&FileChangeRecord],
    abs_path: PathBuf,
    disk: Option<DiskFile>,
) -> Result<PreparedFileRestore, RuntimeError> {
    let (first, last) = (changes[0], changes[changes.len() - 1]);
    let (sampled_disk_blake3, sampled_disk_bytes) = disk.map(|file| (file.blake3, Arc::from(file.bytes))).unzip();
    Ok(PreparedFileRestore {
        change_ids: changes.iter().map(|change| change.id.clone()).collect(),
        path_display: last.path_display.clone(),
        path_key: last.path_key.clone(),
        abs_path,
        before_bytes: load_before_bytes(store, first)?,
        before_blake3: first.before_blake3.clone(),
        sampled_disk_blake3,
        sampled_disk_bytes,
        last_change_id: last.id.clone(),
    })
}

/// The content before the first change. Loaded and verified for every path before the first file is touched, so a
/// missing or damaged snapshot leaves the whole workspace as it is.
fn load_before_bytes(store: &Store, first: &FileChangeRecord) -> Result<Option<Vec<u8>>, RuntimeError> {
    if !first.before_exists {
        return Ok(None);
    }
    let hash = first
        .before_blob_hash
        .as_deref()
        .ok_or_else(|| RuntimeError::InvalidArgument(format!("file_change '{}' missing before_blob_hash", first.id)))?;
    let bytes = store
        .get_blob(hash)?
        .ok_or_else(|| RuntimeError::NotFound(format!("missing pre-write snapshot blob '{hash}'")))?;
    let found = blake3::hash(&bytes).to_hex().to_string();
    if Some(found.as_str()) != first.before_blake3.as_deref() {
        return Err(RuntimeError::InvalidArgument(format!("snapshot blob '{hash}' corrupted (got {found})")));
    }
    Ok(Some(bytes))
}

pub(super) fn apply_prepared_file_restores(
    prepared: Vec<PreparedFileRestore>,
    mut conflicts: Vec<FileRestoreConflict>,
    hook: Option<&dyn RestoreApplyHook>,
) -> (Vec<PlannedFileRestore>, FileRestoreReport) {
    let mut planned = Vec::new();
    let mut restored_paths = Vec::new();
    let mut restored_change_ids = Vec::new();
    let mut unrestored_paths = Vec::new();
    let mut partial_io_error = None;

    for (idx, item) in prepared.iter().enumerate() {
        match restore_one(item, hook) {
            Ok(()) => {}
            Err(NotRestored::Conflict(conflict)) => {
                conflicts.push(conflict);
                continue;
            }
            Err(NotRestored::Io(err)) => {
                partial_io_error = Some(err);
                unrestored_paths.extend(prepared[idx..].iter().map(|rest| rest.path_display.clone()));
                break;
            }
        }
        restored_paths.push(item.path_display.clone());
        restored_change_ids.extend(item.change_ids.iter().cloned());
        planned.push(PlannedFileRestore {
            change_ids: item.change_ids.clone(),
            path_display: item.path_display.clone(),
            path_key: item.path_key.clone(),
            abs_path: item.abs_path.clone(),
            before_blake3: item.before_blake3.clone(),
            last_after_blake3: item.sampled_disk_blake3.clone(),
            pre_revert_disk_bytes: item.sampled_disk_bytes.clone(),
            restored_disk_blake3: if item.before_bytes.is_some() { item.before_blake3.clone() } else { None },
        });
    }

    let all_restored = conflicts.is_empty() && partial_io_error.is_none();
    let report = FileRestoreReport {
        restored_paths,
        restored_change_ids,
        conflicts,
        unrestored_paths,
        partial_io_error,
        all_restored,
    };
    (planned, report)
}

/// Why a path kept its content.
enum NotRestored {
    /// Somebody else changed this file. The other paths can still be restored.
    Conflict(FileRestoreConflict),
    /// The disk refused the change. Going on would only spread a half-restored workspace.
    Io(String),
}

fn restore_one(item: &PreparedFileRestore, hook: Option<&dyn RestoreApplyHook>) -> Result<(), NotRestored> {
    if let Some(hook) = hook {
        hook.before_apply(&item.abs_path).map_err(|err| NotRestored::Io(err.to_string()))?;
    }
    let expected = item.sampled_disk_blake3.as_deref();
    let conflict = |actual_disk_blake3: Option<String>, reason: &str| {
        NotRestored::Conflict(FileRestoreConflict {
            change_id: item.last_change_id.clone(),
            path_display: item.path_display.clone(),
            path_key: item.path_key.clone(),
            expected_after_blake3: item.sampled_disk_blake3.clone(),
            actual_disk_blake3,
            reason: reason.to_owned(),
            code: RejectionCode::RestoreExternalModified,
        })
    };
    let Some(bytes) = &item.before_bytes else {
        return remove_if_unchanged(&item.abs_path, expected).map_err(|blocked| match blocked {
            NotRemoved::NotAFile => conflict(None, "target changed into non-regular file before delete"),
            NotRemoved::Changed(found) => {
                conflict(Some(found), "external modification detected right before file delete")
            }
            NotRemoved::Missing => conflict(None, "target file disappeared externally right before delete"),
            NotRemoved::Io(err) => NotRestored::Io(err),
        });
    };
    match atomic_write_bytes_cas(&item.abs_path, expected, bytes) {
        Ok(()) => Ok(()),
        Err(ToolsError::Rejection(rejection)) if rejection.code == RejectionCode::StaleRevision => {
            let found = rejection
                .detail
                .as_ref()
                .and_then(|detail| detail.get("actual_blake3"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or_else(|| fs::read(&item.abs_path).ok().map(|bytes| blake3::hash(&bytes).to_hex().to_string()));
            Err(conflict(found, &format!("CAS check failed before restore write: {}", rejection.message)))
        }
        Err(err) => Err(NotRestored::Io(err.to_string())),
    }
}

/// Why a file was not deleted.
#[derive(Debug, PartialEq, Eq)]
enum NotRemoved {
    NotAFile,
    /// It has another content, with this hash.
    Changed(String),
    Missing,
    Io(String),
}

/// Deletes the file at `path` if it still has the content `expected`. Check and delete happen under the write lock of
/// the path, so no other writer of this process gets in between.
fn remove_if_unchanged(path: &Path, expected: Option<&str>) -> Result<(), NotRemoved> {
    let lock = file_write_lock(path).map_err(|err| NotRemoved::Io(err.to_string()))?;
    let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    match read_regular_file(path) {
        Ok(Some(file)) if expected != Some(file.blake3.as_str()) => Err(NotRemoved::Changed(file.blake3)),
        Ok(Some(_)) => atomic_remove_file(path).map_err(|err| NotRemoved::Io(err.to_string())),
        Ok(None) if expected.is_some() => Err(NotRemoved::Missing),
        Ok(None) => Ok(()),
        Err(DiskProblem::NotAFile(_)) => Err(NotRemoved::NotAFile),
        Err(DiskProblem::Metadata(err) | DiskProblem::Read(err)) => Err(NotRemoved::Io(err.to_string())),
    }
}

/// Puts the restored files back to their state before the revert, because the store refused its transaction. Returns
/// the paths where that failed, with the reason.
pub(super) fn compensate_restored_files(
    planned: &[PlannedFileRestore],
    hook: Option<&dyn RestoreApplyHook>,
) -> Vec<(String, String)> {
    planned
        .iter()
        .rev()
        .filter_map(|item| compensate_one(item, hook).err().map(|reason| (item.path_display.clone(), reason)))
        .collect()
}

fn compensate_one(item: &PlannedFileRestore, hook: Option<&dyn RestoreApplyHook>) -> Result<(), String> {
    if let Some(hook) = hook {
        hook.before_compensate(&item.abs_path).map_err(|err| err.to_string())?;
    }
    let expected = item.restored_disk_blake3.as_deref();
    match &item.pre_revert_disk_bytes {
        Some(bytes) => atomic_write_bytes_cas(&item.abs_path, expected, bytes).map_err(|err| err.to_string()),
        // There was no file before the revert, for example because the agent had deleted it.
        None => remove_if_unchanged(&item.abs_path, expected).map_err(|blocked| match blocked {
            NotRemoved::NotAFile => "target changed into non-regular file before compensation delete".to_owned(),
            NotRemoved::Changed(found) => {
                format!("CAS mismatch before compensation delete: expected {expected:?}, got {found}")
            }
            NotRemoved::Missing => "restored file disappeared externally before compensation delete".to_owned(),
            NotRemoved::Io(err) => err,
        }),
    }
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_only_deleted_while_it_has_the_expected_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        let hash = |text: &str| blake3::hash(text.as_bytes()).to_hex().to_string();
        let (old, new) = (hash("old"), hash("new"));

        assert_eq!(remove_if_unchanged(&path, None), Ok(()), "nothing there and nothing expected");
        assert_eq!(remove_if_unchanged(&path, Some(&old)), Err(NotRemoved::Missing));

        fs::write(&path, "new").unwrap();
        assert_eq!(remove_if_unchanged(&path, Some(&old)), Err(NotRemoved::Changed(new.clone())));
        assert_eq!(remove_if_unchanged(&path, None), Err(NotRemoved::Changed(new.clone())));
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(remove_if_unchanged(dir.path(), Some(&old)), Err(NotRemoved::NotAFile));

        assert_eq!(remove_if_unchanged(&path, Some(&new)), Ok(()));
        assert!(!path.exists());
    }
}
