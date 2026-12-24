use super::*;

// The event holds the commit state and pins snapshots without advancing a session's
// expected_seq. Keep paths in private store metadata, not in replayable event payloads.
pub(super) const REWIND_JOURNAL: &str = "@rewind-recovery";
pub(super) const REWIND_PENDING: &str = "rewind.intent.pending";
pub(super) const REWIND_COMPLETE: &str = "rewind.intent.completed";
pub(super) const REWIND_CONFLICT: &str = "rewind.intent.conflict";

fn rewind_journal_stream_id(workspace_id: &WorkspaceId) -> String {
    format!("{REWIND_JOURNAL}:{}", workspace_id.as_str())
}

pub(super) fn rewind_intent_key(id: &str) -> String {
    format!("rewind_intent:{id}")
}

#[derive(Serialize, Deserialize)]
pub(super) struct RewindIntent {
    pub(super) session_id: SessionId,
    pub(super) workspace_root: PathBuf,
    pub(super) files: Vec<RewindIntentFile>,
    pub(super) conflicts: Vec<RewindRecoveryConflict>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct RewindIntentFile {
    pub(super) path: PathBuf,
    // The blob key is also the BLAKE3 of the pre-revert file. None means absent.
    pub(super) original_blob: Option<String>,
    pub(super) reverted_hash: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct RewindRecoveryConflict {
    path: PathBuf,
    reason: String,
}

pub(super) fn persist_rewind_intent(
    store: &Store,
    session_id: &SessionId,
    workspace_id: &WorkspaceId,
    workspace_root: &Path,
    prepared: &[PreparedFileRestore],
    now: i64,
) -> Result<Option<String>, RuntimeError> {
    let entries: Vec<_> = prepared
        .iter()
        .filter_map(|file| {
            let reverted_hash = file.before_bytes.as_ref().and(file.before_blake3.as_ref());
            (file.sampled_disk_blake3.as_ref() != reverted_hash).then(|| {
                (
                    RewindIntentFile {
                        path: file.abs_path.clone(),
                        original_blob: file.sampled_disk_blake3.clone(),
                        reverted_hash: reverted_hash.cloned(),
                    },
                    file.sampled_disk_bytes.clone(),
                )
            })
        })
        .collect();
    if entries.is_empty() {
        return Ok(None);
    }
    let workspace_root = workspace_root.canonicalize()?;
    let session_id = session_id.clone();
    let journal_stream = rewind_journal_stream_id(workspace_id);
    let id = next_uid("ev-rewind-intent");
    Ok(Some(store.write_with_snapshot_blobs(move |tx, put_snapshot| {
        // Scope pending recovery lock per workspace (plus any legacy global journal entry)
        // so unrelated workspaces never block each other.
        let pending: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id IN (?1, ?2) AND type=?3)",
            (&journal_stream, REWIND_JOURNAL, REWIND_PENDING),
            |row| row.get(0),
        )?;
        if pending {
            return Err(StoreError::InvalidArgument("a previous file rewind still needs recovery".into()));
        }
        let mut intent = RewindIntent { session_id, workspace_root, files: Vec::new(), conflicts: Vec::new() };
        let mut hashes = BTreeSet::new();
        for (file, bytes) in entries {
            if let Some(bytes) = bytes {
                let hash = file.original_blob.as_deref().expect("sampled file hash");
                if hashes.insert(hash.to_owned()) && put_snapshot(&bytes)?.blake3 != hash {
                    return Err(StoreError::InvalidArgument("rewind snapshot does not match sampled hash".into()));
                }
            }
            intent.files.push(file);
        }
        tx.execute("INSERT OR IGNORE INTO stream(id,kind) VALUES (?1,'session')", [&journal_stream])?;
        tx.execute("UPDATE stream SET last_seq=last_seq+1 WHERE id=?1", [&journal_stream])?;
        tx.execute(
            "INSERT INTO event(event_id,stream_id,seq,type,event_version,at_ms,payload_json)
             SELECT ?1,id,last_seq,?2,1,?3,'{}' FROM stream WHERE id=?4",
            (&id, REWIND_PENDING, now, &journal_stream),
        )?;
        tx.execute(
            "INSERT INTO meta(key,value_json) VALUES (?1,?2)",
            (rewind_intent_key(&id), serde_json::to_string(&intent)?),
        )?;
        for hash in hashes {
            tx.execute(
                "INSERT INTO event_blob(event_id,blob_hash,purpose) VALUES (?1,?2,'rewind-original')",
                (&id, &hash),
            )?;
        }
        Ok(id)
    })?))
}

pub(super) fn clear_rewind_intent(store: &Store, id: &str, kind: &'static str) -> Result<(), StoreError> {
    let id = id.to_owned();
    store.write_with(move |tx, _| {
        tx.execute(
            "DELETE FROM event_blob WHERE event_id IN (SELECT event_id FROM event WHERE event_id=?1 AND type=?2)",
            (&id, kind),
        )?;
        if tx.execute("DELETE FROM event WHERE event_id=?1 AND type=?2", (&id, kind))? == 1 {
            tx.execute("DELETE FROM meta WHERE key=?1", [rewind_intent_key(&id)])?;
        }
        Ok(())
    })
}

// A conflict is terminal for this file; an I/O or snapshot failure is retried on the next startup.
fn recover_rewind_file(store: &Store, root: &Path, file: &RewindIntentFile) -> Result<Option<String>, RuntimeError> {
    let path = &file.path;
    let Some(path_text) = path.to_str() else {
        return Ok(Some("rewind target path is not UTF-8".into()));
    };
    match resolve_workspace_path(root, path_text) {
        Ok(resolved) if resolved.abs == *path => {}
        Ok(_) => return Ok(Some("rewind target now resolves to a different path".into())),
        Err(ToolsError::Io(err)) => return Err(err.into()),
        Err(err) => return Ok(Some(format!("unsafe rewind target: {err}"))),
    }
    let lock = file_write_lock(path)?;
    let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
    let current = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !is_reparse_or_symlink(&meta) => {
            Some(blake3::hash(&fs::read(path)?).to_hex().to_string())
        }
        Ok(_) => return Ok(Some("rewind target is no longer a regular file".into())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    if current == file.original_blob {
        return Ok(None);
    }
    if current != file.reverted_hash {
        return Ok(Some(format!(
            "file changed after rewind: found {current:?}, expected {:?} or {:?}",
            file.original_blob, file.reverted_hash,
        )));
    }
    if let Some(hash) = &file.original_blob {
        drop(guard); // The write helper locks again and repeats the CAS right before rename.
        if file.reverted_hash.is_none() && !path.parent().is_some_and(Path::is_dir) {
            return Ok(Some("rewind target's parent directory disappeared".into()));
        }
        let bytes = store.get_blob(hash)?.ok_or_else(|| RuntimeError::NotFound(format!("rewind snapshot {hash}")))?;
        if blake3::hash(&bytes).to_hex().as_str() != hash {
            return Err(RuntimeError::Io(format!("rewind snapshot {hash} failed BLAKE3 verification")));
        }
        match atomic_write_bytes_cas(path, file.reverted_hash.as_deref(), &bytes) {
            Ok(()) => {}
            Err(err) if err.rejection_code() == Some(RejectionCode::StaleRevision) => {
                return Ok(Some(format!("rewind CAS conflict: {err}")));
            }
            Err(err) => return Err(err.into()),
        }
    } else {
        // Keep the hash check and delete under the same in-process path lock.
        atomic_remove_file(path)?;
    }
    Ok(None)
}

/// Run on cold startup, before sessions and workspace writers are resumed.
pub fn recover_interrupted_reverts(store: &Store) -> Result<(), StoreError> {
    let intents = store.read_with(|conn| {
        let workspace_journal_like = format!("{REWIND_JOURNAL}:%");
        let mut stmt = conn.prepare(
            "SELECT e.event_id,e.type,m.value_json FROM event e
             LEFT JOIN meta m ON m.key='rewind_intent:'||e.event_id
             WHERE (e.stream_id=?1 OR e.stream_id LIKE ?2) AND e.type IN (?3,?4) ORDER BY e.gseq DESC",
        )?;
        let rows = stmt
            .query_map((REWIND_JOURNAL, workspace_journal_like.as_str(), REWIND_PENDING, REWIND_COMPLETE), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))
            })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    for (id, kind, payload) in intents {
        if kind == REWIND_COMPLETE {
            clear_rewind_intent(store, &id, REWIND_COMPLETE)?;
            continue;
        }
        let payload =
            payload.ok_or_else(|| StoreError::NotFound { entity: "rewind intent metadata", id: id.clone() })?;
        let mut intent: RewindIntent = serde_json::from_str(&payload)?;
        let mut retry = Vec::new();
        for file in std::mem::take(&mut intent.files).into_iter().rev() {
            match recover_rewind_file(store, &intent.workspace_root, &file) {
                Ok(None) => {}
                Ok(Some(reason)) => {
                    tracing::warn!(intent_id = %id, session_id = %intent.session_id, path = %file.path.display(), %reason, "rewind recovery conflict");
                    intent.conflicts.push(RewindRecoveryConflict { path: file.path, reason });
                }
                Err(err) => {
                    tracing::warn!(intent_id = %id, path = %file.path.display(), %err, "rewind recovery will retry on next startup");
                    retry.push(file);
                }
            }
        }
        if retry.is_empty() && intent.conflicts.is_empty() {
            clear_rewind_intent(store, &id, REWIND_PENDING)?;
        } else {
            retry.reverse();
            intent.files = retry;
            let next_kind = if intent.files.is_empty() { REWIND_CONFLICT } else { REWIND_PENDING };
            let payload = serde_json::to_string(&intent)?;
            store.write_with(move |tx, _| {
                if tx.execute(
                    "UPDATE event SET type=?1 WHERE event_id=?2 AND type=?3",
                    (next_kind, &id, REWIND_PENDING),
                )? == 1
                {
                    tx.execute("UPDATE meta SET value_json=?1 WHERE key=?2", (&payload, rewind_intent_key(&id)))?;
                    if next_kind == REWIND_CONFLICT {
                        tx.execute("DELETE FROM event_blob WHERE event_id=?1", [&id])?;
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}
