use super::*;

pub(super) fn prepare_file_restores(
    store: &Store,
    workspace_root: &Path,
    records: &[FileChangeRecord],
) -> Result<(Vec<PreparedFileRestore>, Vec<FileRestoreConflict>), RuntimeError> {
    // 按 path_key 分组（BTreeMap 保证确定性顺序），保留各组时间正序 [oldest..newest]。
    let mut groups: BTreeMap<String, Vec<FileChangeRecord>> = BTreeMap::new();
    let mut non_applied: BTreeMap<String, Vec<FileChangeRecord>> = BTreeMap::new();

    for rec in records {
        if rec.phase == "applied" {
            groups.entry(rec.path_key.clone()).or_default().push(rec.clone());
        } else {
            non_applied
                .entry(rec.path_key.clone())
                .or_default()
                .push(rec.clone());
        }
    }

    let mut conflicts: Vec<FileRestoreConflict> = Vec::new();
    let mut blocked_keys: BTreeSet<String> = BTreeSet::new();

    for (path_key, recs) in &non_applied {
        blocked_keys.insert(path_key.clone());
        let last = &recs[recs.len() - 1];
        conflicts.push(FileRestoreConflict {
            change_id: last.id.clone(),
            path_display: last.path_display.clone(),
            path_key: path_key.clone(),
            expected_after_blake3: last.after_blake3.clone(),
            actual_disk_blake3: None,
            reason: format!(
                "file_change '{}' is in phase '{}' (not applied); refusing blind overwrite",
                last.id, last.phase
            ),
            code: if last.phase == "uncertain" {
                RejectionCode::OperationUncertain
            } else {
                RejectionCode::RestoreExternalModified
            },
        });
    }

    let mut prepared: Vec<PreparedFileRestore> = Vec::new();

    for (path_key, mut group) in groups {
        if blocked_keys.contains(&path_key) {
            continue;
        }
        group.sort_by(|a, b| a.prepared_gseq.cmp(&b.prepared_gseq).then_with(|| a.id.cmp(&b.id)));
        let first = &group[0];
        let last = &group[group.len() - 1];
        if let Some(pair) = group.windows(2).find(|pair| {
            pair[0].after_exists != pair[1].before_exists || pair[0].after_blake3 != pair[1].before_blake3
        }) {
            conflicts.push(FileRestoreConflict {
                change_id: last.id.clone(),
                path_display: last.path_display.clone(),
                path_key,
                expected_after_blake3: last.after_blake3.clone(),
                actual_disk_blake3: None,
                reason: format!("discontinuous file change journal between {} and {}; refusing overwrite", pair[0].id, pair[1].id),
                code: RejectionCode::RestoreExternalModified,
            });
            continue;
        }

        let wp = match resolve_workspace_path(workspace_root, &last.path_display) {
            Ok(wp) => wp,
            Err(err) => {
                conflicts.push(FileRestoreConflict {
                    change_id: last.id.clone(),
                    path_display: last.path_display.clone(),
                    path_key,
                    expected_after_blake3: last.after_blake3.clone(),
                    actual_disk_blake3: None,
                    reason: format!("unsafe or unresolvable restore path: {err}"),
                    code: RejectionCode::RestoreExternalModified,
                });
                continue;
            }
        };

        // 对目标磁盘文件执行只读预检与外部修改冲突检测，并采样回退前原内容供事务失败时进程内 CAS 补偿。
        let disk_check: Result<Option<(String, Vec<u8>)>, String> = match fs::symlink_metadata(&wp.abs) {
            Ok(meta) => {
                if is_reparse_or_symlink(&meta) {
                    Err("target on disk was replaced by a symlink or reparse point".to_string())
                } else if meta.is_dir() {
                    Err("target on disk was replaced by a directory".to_string())
                } else if !meta.is_file() {
                    Err("target on disk is not a regular file".to_string())
                } else {
                    match fs::read(&wp.abs) {
                        Ok(bytes) => {
                            let h = blake3::hash(&bytes).to_hex().to_string();
                            Ok(Some((h, bytes)))
                        }
                        Err(e) => Err(format!("failed to read disk file: {e}")),
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("failed to inspect disk metadata: {e}")),
        };

        let (sampled_disk_blake3, sampled_disk_bytes) = match disk_check {
            Err(reason) => {
                conflicts.push(FileRestoreConflict {
                    change_id: last.id.clone(),
                    path_display: last.path_display.clone(),
                    path_key,
                    expected_after_blake3: last.after_blake3.clone(),
                    actual_disk_blake3: None,
                    reason,
                    code: RejectionCode::RestoreExternalModified,
                });
                continue;
            }
            Ok(Some((actual_hash, actual_bytes))) => {
                if !last.after_exists {
                    conflicts.push(FileRestoreConflict {
                        change_id: last.id.clone(),
                        path_display: last.path_display.clone(),
                        path_key,
                        expected_after_blake3: None,
                        actual_disk_blake3: Some(actual_hash),
                        reason: "file was deleted by agent but recreated externally on disk"
                            .to_string(),
                        code: RejectionCode::RestoreExternalModified,
                    });
                    continue;
                }
                if last.after_blake3.as_deref() != Some(actual_hash.as_str()) {
                    conflicts.push(FileRestoreConflict {
                        change_id: last.id.clone(),
                        path_display: last.path_display.clone(),
                        path_key,
                        expected_after_blake3: last.after_blake3.clone(),
                        actual_disk_blake3: Some(actual_hash),
                        reason: "external modification detected: disk BLAKE3 differs from recorded after_blake3".to_string(),
                        code: RejectionCode::RestoreExternalModified,
                    });
                    continue;
                }
                (Some(actual_hash), Some(Arc::from(actual_bytes)))
            }
            Ok(None) => {
                if last.after_exists {
                    conflicts.push(FileRestoreConflict {
                        change_id: last.id.clone(),
                        path_display: last.path_display.clone(),
                        path_key,
                        expected_after_blake3: last.after_blake3.clone(),
                        actual_disk_blake3: None,
                        reason: "external deletion detected: expected file on disk is missing"
                            .to_string(),
                        code: RejectionCode::RestoreExternalModified,
                    });
                    continue;
                }
                (None, None)
            }
        };

        // 动盘之前先把所有前置快照 Blob 加载并完成 BLAKE3 完整性校验；任一失败则零盘改动返回 Err。
        let before_bytes = if first.before_exists {
            let hash = first.before_blob_hash.as_deref().ok_or_else(|| {
                RuntimeError::InvalidArgument(format!(
                    "file_change '{}' missing before_blob_hash",
                    first.id
                ))
            })?;
            let bytes = store.get_blob(hash)?.ok_or_else(|| {
                RuntimeError::NotFound(format!("missing pre-write snapshot blob '{hash}'"))
            })?;
            let actual_blob_hash = blake3::hash(&bytes).to_hex().to_string();
            if Some(actual_blob_hash.as_str()) != first.before_blake3.as_deref() {
                return Err(RuntimeError::InvalidArgument(format!(
                    "snapshot blob '{hash}' corrupted (got {actual_blob_hash})"
                )));
            }
            Some(bytes)
        } else {
            None
        };

        prepared.push(PreparedFileRestore {
            change_ids: group.iter().map(|r| r.id.clone()).collect(),
            path_display: last.path_display.clone(),
            path_key,
            abs_path: wp.abs,
            before_exists: first.before_exists,
            before_bytes,
            before_blake3: first.before_blake3.clone(),
            sampled_disk_blake3,
            sampled_disk_bytes,
            last_change_id: last.id.clone(),
        });
    }

    Ok((prepared, conflicts))
}

pub(super) fn apply_prepared_file_restores(
    prepared: Vec<PreparedFileRestore>,
    mut conflicts: Vec<FileRestoreConflict>,
    hook: Option<&dyn RestoreApplyHook>,
) -> (Vec<PlannedFileRestore>, FileRestoreReport) {
    let mut planned: Vec<PlannedFileRestore> = Vec::new();
    let mut restored_paths: Vec<String> = Vec::new();
    let mut restored_change_ids: Vec<ChangeId> = Vec::new();
    let mut unrestored_paths: Vec<String> = Vec::new();
    let mut partial_io_error: Option<String> = None;

    for (idx, item) in prepared.iter().enumerate() {
        if let Some(h) = hook {
            if let Err(err) = h.before_apply(&item.abs_path) {
                partial_io_error = Some(err.to_string());
                unrestored_paths.extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                break;
            }
        }

        match &item.before_bytes {
            Some(bytes) => {
                match atomic_write_bytes_cas(
                    &item.abs_path,
                    item.sampled_disk_blake3.as_deref(),
                    bytes,
                ) {
                    Ok(()) => {}
                    Err(ToolsError::Rejection(rej))
                        if rej.code == RejectionCode::StaleRevision =>
                    {
                        let actual_disk_blake3 = rej
                            .detail
                            .as_ref()
                            .and_then(|d| d.get("actual_blake3"))
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .or_else(|| {
                                fs::read(&item.abs_path)
                                    .ok()
                                    .map(|b| blake3::hash(&b).to_hex().to_string())
                            });
                        conflicts.push(FileRestoreConflict {
                            change_id: item.last_change_id.clone(),
                            path_display: item.path_display.clone(),
                            path_key: item.path_key.clone(),
                            expected_after_blake3: item.sampled_disk_blake3.clone(),
                            actual_disk_blake3,
                            reason: format!("CAS check failed before restore write: {}", rej.message),
                            code: RejectionCode::RestoreExternalModified,
                        });
                        continue;
                    }
                    Err(err) => {
                        partial_io_error = Some(err.to_string());
                        unrestored_paths
                            .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                        break;
                    }
                }
            }
            None => {
                // Keep recheck + delete indivisible with respect to other in-process writers.
                let lock = match file_write_lock(&item.abs_path) {
                    Ok(lock) => lock,
                    Err(err) => {
                        partial_io_error = Some(err.to_string());
                        unrestored_paths.extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                        break;
                    }
                };
                let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                // 删除分支执行前再复核文件存在性、类型与 BLAKE3 哈希。
                match fs::symlink_metadata(&item.abs_path) {
                    Ok(meta) => {
                        if is_reparse_or_symlink(&meta) || meta.is_dir() || !meta.is_file() {
                            conflicts.push(FileRestoreConflict {
                                change_id: item.last_change_id.clone(),
                                path_display: item.path_display.clone(),
                                path_key: item.path_key.clone(),
                                expected_after_blake3: item.sampled_disk_blake3.clone(),
                                actual_disk_blake3: None,
                                reason: "target changed into non-regular file before delete"
                                    .to_string(),
                                code: RejectionCode::RestoreExternalModified,
                            });
                            continue;
                        }
                        let cur_bytes = match fs::read(&item.abs_path) {
                            Ok(b) => b,
                            Err(err) => {
                                partial_io_error = Some(err.to_string());
                                unrestored_paths
                                    .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                                break;
                            }
                        };
                        let cur_hash = blake3::hash(&cur_bytes).to_hex().to_string();
                        if item.sampled_disk_blake3.as_deref() != Some(cur_hash.as_str()) {
                            conflicts.push(FileRestoreConflict {
                                change_id: item.last_change_id.clone(),
                                path_display: item.path_display.clone(),
                                path_key: item.path_key.clone(),
                                expected_after_blake3: item.sampled_disk_blake3.clone(),
                                actual_disk_blake3: Some(cur_hash),
                                reason: "external modification detected right before file delete"
                                    .to_string(),
                                code: RejectionCode::RestoreExternalModified,
                            });
                            continue;
                        }
                        if let Err(err) = atomic_remove_file(&item.abs_path) {
                            partial_io_error = Some(err.to_string());
                            unrestored_paths
                                .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if item.sampled_disk_blake3.is_some() {
                            conflicts.push(FileRestoreConflict {
                                change_id: item.last_change_id.clone(),
                                path_display: item.path_display.clone(),
                                path_key: item.path_key.clone(),
                                expected_after_blake3: item.sampled_disk_blake3.clone(),
                                actual_disk_blake3: None,
                                reason: "target file disappeared externally right before delete"
                                    .to_string(),
                                code: RejectionCode::RestoreExternalModified,
                            });
                            continue;
                        }
                    }
                    Err(err) => {
                        partial_io_error = Some(err.to_string());
                        unrestored_paths
                            .extend(prepared[idx..].iter().map(|p| p.path_display.clone()));
                        break;
                    }
                }
            }
        }

        restored_paths.push(item.path_display.clone());
        restored_change_ids.extend(item.change_ids.iter().cloned());
        let restored_disk_blake3 = if item.before_bytes.is_some() {
            item.before_blake3.clone()
        } else {
            None
        };
        planned.push(PlannedFileRestore {
            change_ids: item.change_ids.clone(),
            path_display: item.path_display.clone(),
            path_key: item.path_key.clone(),
            abs_path: item.abs_path.clone(),
            before_exists: item.before_exists,
            before_bytes: None,
            before_blake3: item.before_blake3.clone(),
            last_after_blake3: item.sampled_disk_blake3.clone(),
            pre_revert_disk_bytes: item.sampled_disk_bytes.clone(),
            restored_disk_blake3,
            last_change_id: item.last_change_id.clone(),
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

/// 进程内补偿回滚：当 SQLite 事务提交失败时，用 CAS 把已恢复的磁盘文件写回/删回回退前原状。
/// In-process CAS compensation when the final SQLite commit fails after files were restored.
pub(super) fn compensate_restored_files(
    planned: &[PlannedFileRestore],
    hook: Option<&dyn RestoreApplyHook>,
) -> Vec<(String, String)> {
    let mut failures = Vec::new();
    for item in planned.iter().rev() {
        if let Some(h) = hook {
            if let Err(err) = h.before_compensate(&item.abs_path) {
                failures.push((item.path_display.clone(), err.to_string()));
                continue;
            }
        }
        match &item.pre_revert_disk_bytes {
            Some(orig_bytes) => {
                if let Err(err) = atomic_write_bytes_cas(
                    &item.abs_path,
                    item.restored_disk_blake3.as_deref(),
                    orig_bytes,
                ) {
                    failures.push((item.path_display.clone(), err.to_string()));
                }
            }
            None => {
                // 回退前磁盘原本无此文件（例如 agent 删除后由回退重建）；补偿需在 CAS 校验后删除它。
                let lock = match file_write_lock(&item.abs_path) {
                    Ok(lock) => lock,
                    Err(err) => {
                        failures.push((item.path_display.clone(), err.to_string()));
                        continue;
                    }
                };
                let _path_guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                match fs::symlink_metadata(&item.abs_path) {
                    Ok(meta) => {
                        if is_reparse_or_symlink(&meta) || meta.is_dir() || !meta.is_file() {
                            failures.push((
                                item.path_display.clone(),
                                "target changed into non-regular file before compensation delete"
                                    .to_string(),
                            ));
                            continue;
                        }
                        match fs::read(&item.abs_path) {
                            Ok(cur_bytes) => {
                                let cur_hash = blake3::hash(&cur_bytes).to_hex().to_string();
                                if item.restored_disk_blake3.as_deref() != Some(cur_hash.as_str()) {
                                    failures.push((
                                        item.path_display.clone(),
                                        format!(
                                            "CAS mismatch before compensation delete: expected {:?}, got {cur_hash}",
                                            item.restored_disk_blake3
                                        ),
                                    ));
                                    continue;
                                }
                                if let Err(err) = atomic_remove_file(&item.abs_path) {
                                    failures.push((item.path_display.clone(), err.to_string()));
                                }
                            }
                            Err(err) => {
                                failures.push((item.path_display.clone(), err.to_string()));
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        // 回退本身也让该路径保持缺失（agent 新建后又删除）时，缺失即回退前状态。
                        if item.restored_disk_blake3.is_some() {
                            failures.push((
                                item.path_display.clone(),
                                "restored file disappeared externally before compensation delete"
                                    .to_string(),
                            ));
                        }
                    }
                    Err(err) => {
                        failures.push((item.path_display.clone(), err.to_string()));
                    }
                }
            }
        }
    }
    failures
}

