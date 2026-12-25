//! Collects the notes a turn leaves behind, with the messages that prove them.

use super::*;

impl<B, T> SessionActor<B, T>
where
    B: RuntimeBackend,
    T: ToolRunner,
{
    /// Returns the position of the event.
    pub(super) async fn record_note(&mut self, note: LedgerNoteEntry) -> Result<u64, RuntimeError> {
        if self.tower_engine.is_none() {
            return Err(RuntimeError::InvalidArgument("context_config is required for record_note".to_string()));
        }
        let (store, sid, stored) = (Arc::clone(&self.store), self.session_id.clone(), note.clone());
        let events = tokio::task::spawn_blocking(move || execute_store_record_note(&store, &sid, &stored))
            .await
            .map_err(|err| RuntimeError::Store(format!("record_note task failed: {err}")))??;
        if let Some(engine) = self.tower_engine.as_mut() {
            engine.upsert_note(note);
        }
        Ok(events.last().map_or(0, |(seq, _)| *seq))
    }

    /// The tower keeps the note as revoked, as it would after a replay of the events. Returns whether the session had
    /// the note, and its newest position.
    pub(super) async fn delete_note(&mut self, note_id: String) -> Result<(bool, u64), RuntimeError> {
        let (store, sid) = (Arc::clone(&self.store), self.session_id.clone());
        let (note, seq) = tokio::task::spawn_blocking(move || execute_store_delete_note(&store, &sid, &note_id))
            .await
            .map_err(|err| RuntimeError::Store(format!("delete_note task failed: {err}")))??;
        let deleted = note.is_some();
        if let (Some(engine), Some(note)) = (self.tower_engine.as_mut(), note) {
            engine.upsert_note(note);
        }
        Ok((deleted, seq))
    }

    pub(super) fn extract_turn_notes(
        &self,
        turn_messages: &mut [Message],
        rejections: &mut Vec<RejectionError>,
    ) -> Vec<LedgerNoteEntry> {
        let stored = if self.may_hold_notes(turn_messages) {
            stored_message_seqs(&self.store, self.session_id.as_str())
        } else {
            BTreeSet::new()
        };
        self.extract_turn_notes_with_stored(turn_messages, rejections, stored)
    }

    /// Every stored message sequence, against which the evidence of the notes in `messages` is checked.
    /// Loaded on a blocking thread, and only when a reply holds a note.
    pub(super) async fn stored_note_evidence(&mut self, messages: &[Message]) -> BTreeSet<u64> {
        if !self.may_hold_notes(messages) {
            return BTreeSet::new();
        }
        let store = Arc::clone(&self.store);
        let session = self.session_id.to_string();
        tokio::task::spawn_blocking(move || stored_message_seqs(&store, &session)).await.unwrap_or_default()
    }

    /// Whether a reply can yield a note. The stored sequences only check the evidence of notes, so a
    /// turn without one does not have to load every message sequence of the session.
    pub(super) fn may_hold_notes(&self, messages: &[Message]) -> bool {
        self.features.enable_inline_notes
            && messages.iter().any(|message| {
                message.role == Role::Assistant
                    && message.extracted_notes.is_empty()
                    && message
                        .blocks
                        .iter()
                        .any(|block| matches!(block, Block::Text { text } if text.contains("<note")))
            })
    }

    pub(super) fn extract_turn_notes_with_stored(
        &self,
        turn_messages: &mut [Message],
        rejections: &mut Vec<RejectionError>,
        stored: BTreeSet<u64>,
    ) -> Vec<LedgerNoteEntry> {
        let mut valid_seqs: BTreeSet<u64> = self.window_messages.iter().map(|m| m.seq).collect();
        for m in turn_messages.iter() {
            valid_seqs.insert(m.seq);
        }
        valid_seqs.extend(stored);
        let mut extracted_notes: Vec<LedgerNoteEntry> = Vec::new();
        for msg in turn_messages {
            if msg.role != Role::Assistant || !msg.extracted_notes.is_empty() {
                continue;
            }
            let mut note_idx = 0usize;
            for blk in &msg.blocks {
                if let Block::Text { text } = blk {
                    let res = extract_notes_with_seqs(text, &self.features, &valid_seqs);
                    rejections.extend(res.diagnostics);
                    for mut tag in res.notes {
                        // Normalize enums like the legacy server path so notes cannot abort a turn transaction.
                        if !matches!(
                            tag.kind.as_str(),
                            "decision" | "progress" | "constraint" | "reasoning" | "pinned_slice"
                        ) {
                            tag.kind = "progress".into();
                        }
                        if tag.status.as_deref() == Some("completed") {
                            tag.status = Some("done".into());
                        } else if tag.status.as_deref().is_some_and(|s| {
                            !matches!(s, "todo" | "active" | "done" | "blocked" | "revoked" | "unverified_evidence")
                        }) {
                            tag.status = None;
                        }
                        note_idx += 1;
                        msg.extracted_notes.push(tag.clone());
                        extracted_notes.push(LedgerNoteEntry {
                            id: format!("note-{}-{note_idx}", msg.id.0),
                            kind: tag.kind,
                            task_key: tag.task_key,
                            status: tag.status,
                            content: tag.content,
                            evidence_seq: tag.evidence_seq,
                            is_pinned: false,
                        });
                    }
                }
            }
        }
        extracted_notes
    }
}

/// Sequence numbers of the session's stored messages. When they cannot be read the set is empty,
/// and a note that points at one of them is stored as unverified.
fn stored_message_seqs(store: &Store, session: &str) -> BTreeSet<u64> {
    store.read_with(|c| harness_store::part_compaction::session_seqs(c, session, u64::MAX)).unwrap_or_else(|err| {
        eprintln!(
            "session {session}: could not read the stored sequence numbers, note evidence stays unverified: {err}"
        );
        BTreeSet::new()
    })
}
