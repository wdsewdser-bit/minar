//! One write transaction of one session: it appends events in order and keeps the rows they describe in step.

use harness_store::TxBlobs;

use super::*;

pub(super) struct SessionTx<'a, 'b> {
    pub(super) tx: &'a Transaction<'a>,
    blobs: &'a mut TxBlobs<'b>,
    pub(super) session_id: SessionId,
    pub(super) at_ms: i64,
    /// Run and operation that the appended events belong to.
    pub(super) run_id: Option<RunId>,
    pub(super) operation_id: Option<OperationId>,
    last_seq: u64,
    events: Vec<(u64, PersistentEvent)>,
}

/// Runs one change of a session in a write transaction. Returns its result and the events it appended.
#[track_caller]
pub(super) fn change_session<T: Send + 'static>(
    store: &Store,
    session_id: &SessionId,
    at_ms: i64,
    change: impl FnOnce(&mut SessionTx<'_, '_>) -> Result<T, StoreError> + Send + 'static,
) -> Result<(T, Vec<(u64, PersistentEvent)>), StoreError> {
    let session_id = session_id.clone();
    store.write_with_blobs(move |tx, blobs| {
        let last_seq = tx
            .prepare_cached("SELECT last_seq FROM stream WHERE id = ?1")?
            .query_row([session_id.as_str()], |row| row.get(0))
            .optional()?
            .ok_or_else(|| StoreError::NotFound { entity: "stream", id: session_id.0.clone() })?;
        let mut session =
            SessionTx { tx, blobs, session_id, at_ms, run_id: None, operation_id: None, last_seq, events: Vec::new() };
        let result = change(&mut session)?;
        Ok((result, session.events))
    })
}

impl SessionTx<'_, '_> {
    /// Sequence number of the newest event of the session.
    pub(super) fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Position of the newest event over all sessions.
    pub(super) fn latest_gseq(&self) -> Result<u64, StoreError> {
        Ok(self.tx.query_row("SELECT COALESCE(MAX(gseq), 0) FROM event", [], |row| row.get(0))?)
    }

    pub(super) fn events(&self) -> &[(u64, PersistentEvent)] {
        &self.events
    }

    /// Appends an event and reports it to the caller of the change.
    pub(super) fn append(&mut self, event: PersistentEvent) -> Result<AppendedEvent, StoreError> {
        self.append_as(&next_uid("ev"), event)
    }

    /// Like [`Self::append`], for an event that another row refers to by its ID.
    pub(super) fn append_as(&mut self, event_id: &str, event: PersistentEvent) -> Result<AppendedEvent, StoreError> {
        let mut tagged = serde_json::to_value(&event)?;
        let payload = tagged["data"].take();
        let kind =
            tagged["type"].as_str().ok_or_else(|| StoreError::InvalidArgument("missing event type tag".to_owned()))?;
        let appended = self.write_event(event_id, kind, &payload)?;
        self.events.push((appended.seq, event));
        Ok(appended)
    }

    /// Appends an event that the caller of the change does not get back.
    pub(super) fn append_unreported(&mut self, kind: &str, payload: &Value) -> Result<AppendedEvent, StoreError> {
        self.write_event(&next_uid("ev"), kind, payload)
    }

    fn write_event(&mut self, event_id: &str, kind: &str, payload: &Value) -> Result<AppendedEvent, StoreError> {
        let appended = append_in_tx(
            self.tx,
            &NewEvent {
                event_id,
                stream_id: self.session_id.as_str(),
                kind,
                at_ms: self.at_ms,
                operation_id: self.operation_id.as_ref().map(|id| id.as_str()),
                run_id: self.run_id.as_ref().map(|id| id.as_str()),
                payload,
            },
        )?;
        self.last_seq = appended.seq;
        Ok(appended)
    }

    pub(super) fn put_json(&mut self, json: &[u8]) -> Result<BlobRef, StoreError> {
        self.blobs.put(self.tx, json, "application/json")
    }

    /// Stores a message of a turn. A step stores its messages at once and the turn stores them again when it is
    /// sealed: the later event wins.
    pub(super) fn store_message(&mut self, msg: &mut Message) -> Result<(), StoreError> {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            Role::System => "system_squash",
        };
        let notes = (1..=msg.extracted_notes.len()).map(|n| NoteId(format!("note-{}-{n}", msg.id.0))).collect();
        let finish = if msg.complete { "stop" } else { "partial" };
        self.write_message(msg, role, finish, notes)
    }

    /// Stores the message that takes the place of a folded part of the conversation.
    pub(super) fn store_squash(&mut self, msg: &mut Message, finish: &str) -> Result<(), StoreError> {
        self.write_message(msg, "system_squash", finish, Vec::new())
    }

    fn write_message(
        &mut self,
        msg: &mut Message,
        role: &str,
        finish: &str,
        extracted_notes: Vec<NoteId>,
    ) -> Result<(), StoreError> {
        // The stored body names its own position.
        msg.seq = self.last_seq + 1;
        let content_ref = self.put_json(&serde_json::to_vec(msg)?)?;
        let body_hash = content_ref.blake3.clone();
        let event_id = next_uid("ev");
        self.append_as(
            &event_id,
            PersistentEvent::MessageFinalized {
                message_id: msg.id.clone(),
                role: msg.role,
                content_ref,
                extracted_notes,
                finish: finish.to_owned(),
                complete: msg.complete,
            },
        )?;
        let reasoning_tokens = msg
            .native_items
            .iter()
            .rev()
            .find(|item| item.kind == "token_usage")
            .and_then(|item| item.payload["reasoning_tokens"].as_u64())
            .unwrap_or(0);
        self.tx
            .prepare_cached(
                "INSERT INTO message(id, session_id, run_id, role, finalized_seq, body_hash, skeletal_summary,
                                     is_pinned, complete, source_event_id, raw_thinking_tokens)
                 VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET finalized_seq=excluded.finalized_seq, body_hash=excluded.body_hash,
                     skeletal_summary=excluded.skeletal_summary, complete=excluded.complete,
                     source_event_id=excluded.source_event_id, raw_thinking_tokens=excluded.raw_thinking_tokens",
            )?
            .execute((
                msg.id.as_str(),
                self.session_id.as_str(),
                role,
                msg.seq,
                body_hash,
                msg.skeletal_summary.as_str(),
                msg.is_pinned,
                msg.complete,
                event_id,
                reasoning_tokens.min(i64::MAX as u64),
            ))?;
        Ok(())
    }

    pub(super) fn store_note(
        &mut self,
        note: &LedgerNoteEntry,
        evidence_status: Option<String>,
        source: NoteSource,
    ) -> Result<(), StoreError> {
        let event_id = next_uid("ev");
        self.append_as(
            &event_id,
            PersistentEvent::NoteRecorded {
                note_id: NoteId(note.id.clone()),
                session_id: self.session_id.clone(),
                kind: note.kind.clone(),
                task_key: note.task_key.clone(),
                status: note.status.clone(),
                content: note.content.clone(),
                evidence_seq: note.evidence_seq,
                evidence_status,
                is_pinned: note.is_pinned,
                source,
            },
        )?;
        if let Some(seq) = note.evidence_seq {
            harness_store::part_compaction::materialize_seq(self.tx, self.session_id.as_str(), seq)?;
        }
        self.tx
            .prepare_cached(
                "INSERT OR REPLACE INTO ledger_note(id, session_id, kind, task_key, status, content, evidence_seq,
                                                    is_pinned, source_event_id, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            )?
            .execute((
                note.id.as_str(),
                self.session_id.as_str(),
                note.kind.as_str(),
                note.task_key.as_deref(),
                note.status.as_deref(),
                note.content.as_str(),
                note.evidence_seq,
                note.is_pinned,
                event_id,
                self.at_ms,
            ))?;
        Ok(())
    }

    /// Deletes a note and tells every reader of the events that it no longer counts. Returns the note as the events
    /// leave it, or `None` where the session has no such note.
    pub(super) fn delete_note(&mut self, note_id: &str) -> Result<Option<LedgerNoteEntry>, StoreError> {
        let note = self
            .tx
            .query_row(
                "DELETE FROM ledger_note WHERE session_id=?1 AND id=?2
                 RETURNING id, kind, task_key, content, evidence_seq",
                (self.session_id.as_str(), note_id),
                |row| {
                    Ok(LedgerNoteEntry {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        task_key: row.get(2)?,
                        status: Some("revoked".to_owned()),
                        content: row.get(3)?,
                        evidence_seq: row.get(4)?,
                        is_pinned: false,
                    })
                },
            )
            .optional()?;
        if let Some(note) = note.clone() {
            self.append(PersistentEvent::NoteRecorded {
                note_id: NoteId(note.id),
                session_id: self.session_id.clone(),
                kind: note.kind,
                task_key: note.task_key,
                status: note.status,
                content: note.content,
                evidence_seq: note.evidence_seq,
                evidence_status: None,
                is_pinned: note.is_pinned,
                source: NoteSource::UserRpc,
            })?;
        }
        Ok(note)
    }

    /// Pins or unpins the stored note. The caller appends the event.
    pub(super) fn pin_note(&mut self, note_id: &str, pinned: bool) -> Result<(), StoreError> {
        let changed = self.tx.execute(
            "UPDATE ledger_note SET is_pinned = ?1, updated_at_ms = ?2 WHERE session_id = ?3 AND id = ?4",
            (pinned, self.at_ms, self.session_id.as_str(), note_id),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound { entity: "ledger_note", id: note_id.to_owned() });
        }
        Ok(())
    }

    /// Seals a checkpoint. The position of the entry is the position of its event, so it is filled in here.
    pub(super) fn seal_checkpoint(
        &mut self,
        mut entry: CheckpointEntry,
        basis: Option<&CheckpointId>,
    ) -> Result<CheckpointEntry, StoreError> {
        entry.through_seq = self.last_seq + 1;
        entry.through_gseq = self
            .append(PersistentEvent::CheckpointSealed {
                checkpoint_id: entry.checkpoint_id.clone(),
                through_seq: entry.through_seq,
                context_hash: entry.context_hash.clone(),
                backend_checkpoint_ref: entry.backend_checkpoint_ref.clone(),
                file_change_cut: entry.file_change_cut.to_string(),
                is_tx_start: entry.is_tx_start,
            })?
            .gseq;
        self.tx.execute(
            "INSERT INTO checkpoint(id, session_id, through_seq, through_gseq, epoch_no, basis_checkpoint_id,
                                    context_spec_hash, context_hash, file_change_cut, is_tx_start,
                                    has_applied_writes, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11)",
            (
                entry.checkpoint_id.as_str(),
                self.session_id.as_str(),
                entry.through_seq,
                entry.through_gseq,
                entry.epoch_no,
                basis.map(|id| id.as_str()),
                entry.context_hash.as_str(),
                entry.file_change_cut,
                entry.is_tx_start,
                entry.has_applied_writes,
                self.at_ms,
            ),
        )?;
        Ok(entry)
    }

    /// Makes a sealed checkpoint the active one. An open file transaction ends with it.
    pub(super) fn activate_checkpoint(&mut self, checkpoint: &CheckpointId) -> Result<(), StoreError> {
        self.tx.execute(
            "UPDATE session SET active_checkpoint_id=?1, tx_start_checkpoint_id=NULL, updated_at_ms=?2 WHERE id=?3",
            (checkpoint.as_str(), self.at_ms, self.session_id.as_str()),
        )?;
        Ok(())
    }

    pub(super) fn set_epoch(&mut self, epoch_no: u64) -> Result<(), StoreError> {
        self.tx.execute("UPDATE session SET epoch_no=?1 WHERE id=?2", (epoch_no, self.session_id.as_str()))?;
        Ok(())
    }

    pub(super) fn touch(&mut self) -> Result<(), StoreError> {
        self.tx.execute("UPDATE session SET updated_at_ms=?1 WHERE id=?2", (self.at_ms, self.session_id.as_str()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use harness_store::StoreConfig;
    use harness_types::DeviceId;

    use super::*;

    fn store_with_session() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        store
            .write_with(|tx, _| {
                tx.execute_batch(
                    "INSERT INTO workspace(id,path_display,path_key,created_at_ms) VALUES('w','w','w',1);
                     INSERT INTO stream(id,kind) VALUES('s','session');
                     INSERT INTO session(id,workspace_id,title,backend_id,model_id,features_json,policy_json,
                                         settings_json,state,created_at_ms,updated_at_ms)
                         VALUES('s','w','test','test','one','{}','{}','{}','idle',1,1);",
                )?;
                Ok(())
            })
            .unwrap();
        (dir, store)
    }

    fn warning(code: &str) -> PersistentEvent {
        PersistentEvent::ProviderWarning { code: code.to_owned(), message: String::new() }
    }

    fn user_message(text: String) -> Message {
        Message {
            id: MessageId::new("m"),
            seq: 0,
            role: Role::User,
            blocks: vec![Block::Text { text }],
            extracted_notes: Vec::new(),
            skeletal_summary: String::new(),
            canonical_bytes_ref: None,
            source: Provenance::User { device_id: DeviceId::new("d") },
            is_pinned: false,
            complete: true,
            native_items: Vec::new(),
        }
    }

    #[test]
    fn events_come_back_with_the_numbers_they_have_in_the_store() {
        let (_dir, store) = store_with_session();
        let sid = SessionId::new("s");
        change_session(&store, &sid, 1, |session| session.append(warning("earlier"))).unwrap();

        let (seen, reported) = change_session(&store, &sid, 2, |session| {
            session.run_id = Some(RunId::new("r"));
            session.append(warning("first"))?;
            session.append_unreported("session.changed", &json!({"patch": 1}))?;
            session.append(warning("last"))?;
            Ok((session.last_seq(), session.latest_gseq()?))
        })
        .unwrap();

        assert_eq!(reported, [(2, warning("first")), (4, warning("last"))]);
        let stored: Vec<(u64, u64, String, String, Option<String>, i64)> = store
            .read_with(|c| {
                let mut q =
                    c.prepare("SELECT seq,gseq,type,payload_json,run_id,at_ms FROM event WHERE seq>1 ORDER BY seq")?;
                let rows =
                    q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        let kinds: Vec<_> = stored.iter().map(|row| (row.0, row.2.as_str())).collect();
        assert_eq!(kinds, [(2, "provider.warning"), (3, "session.changed"), (4, "provider.warning")]);
        assert_eq!(serde_json::from_str::<Value>(&stored[0].3).unwrap(), json!({"code": "first", "message": ""}));
        assert!(stored.iter().all(|row| row.4.as_deref() == Some("r") && row.5 == 2));
        assert_eq!(seen, (4, stored[2].1));
        store.shutdown().unwrap();
    }

    #[test]
    fn a_failed_change_leaves_no_event_and_no_blob_file() {
        let (dir, store) = store_with_session();
        let result = change_session(&store, &SessionId::new("s"), 1, |session| -> Result<(), _> {
            session.store_message(&mut user_message("x".repeat(1 << 20)))?;
            Err(StoreError::InvalidArgument("the next step failed".into()))
        });

        assert!(matches!(result, Err(StoreError::InvalidArgument(_))));
        let (events, messages, last_seq): (u64, u64, u64) = store
            .read_with(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT COUNT(*) FROM event), (SELECT COUNT(*) FROM message),
                            (SELECT last_seq FROM stream WHERE id='s')",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .unwrap();
        assert_eq!((events, messages, last_seq), (0, 0, 0));
        let files = fs::read_dir(dir.path().join("blobs")).map_or(0, Iterator::count);
        assert_eq!(files, 0);
        store.shutdown().unwrap();
    }

    #[test]
    fn an_unknown_session_is_reported_and_not_created() {
        let (_dir, store) = store_with_session();
        let result = change_session(&store, &SessionId::new("gone"), 1, |session| session.append(warning("lost")));
        assert!(matches!(result, Err(StoreError::NotFound { entity: "stream", id }) if id == "gone"));
        store.shutdown().unwrap();
    }

    #[test]
    fn a_message_that_is_stored_again_moves_to_its_newest_event() {
        let (_dir, store) = store_with_session();
        let sid = SessionId::new("s");
        change_session(&store, &sid, 1, |session| session.store_message(&mut user_message("draft".into()))).unwrap();
        change_session(&store, &sid, 2, |session| session.store_message(&mut user_message("final".into()))).unwrap();

        let rows: Vec<(u64, String)> = store
            .read_with(|c| {
                let mut q = c.prepare(
                    "SELECT m.finalized_seq, m.body_hash FROM message m
                     JOIN event e ON e.event_id=m.source_event_id AND e.seq=m.finalized_seq",
                )?;
                let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, 2);
        let body: Message = serde_json::from_slice(&store.get_blob(&rows[0].1).unwrap().unwrap()).unwrap();
        assert_eq!(body, Message { seq: 2, ..user_message("final".into()) });
        store.shutdown().unwrap();
    }
}
