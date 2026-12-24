//! Rebuilds the context of a session from its events and content-addressed blobs alone.

use super::*;
use harness_store::part_compaction::EventBounds;
use harness_store::EventRecord;

fn decode_message_from_blob(
    store: &Store,
    message_id: &MessageId,
    role: Role,
    seq: u64,
    content_ref: &BlobRef,
    complete: bool,
) -> Result<Message, RuntimeError> {
    let message = |blocks: Vec<Block>| Message {
        id: message_id.clone(),
        seq,
        role,
        blocks,
        extracted_notes: Vec::new(),
        skeletal_summary: String::new(),
        canonical_bytes_ref: None,
        source: Provenance::CoreSynthetic,
        is_pinned: false,
        complete,
        native_items: Vec::new(),
    };
    let Some(bytes) = store.get_blob(&content_ref.blake3)? else {
        return Ok(message(Vec::new()));
    };
    if content_ref.media_type == "application/json" {
        if let Ok(stored) = serde_json::from_slice::<Message>(&bytes) {
            return Ok(Message { id: message_id.clone(), seq, ..stored });
        }
        if let Ok(blocks) = serde_json::from_slice::<Vec<Block>>(&bytes) {
            return Ok(message(blocks));
        }
    }
    Ok(message(vec![Block::Text { text: String::from_utf8_lossy(&bytes).into_owned() }]))
}

/// Advice that was given or is still waiting belongs to one epoch only, also when the snapshot of the next is missing.
fn apply_epoch_into_tower_state(epoch_id: EpochId, tower_state: &mut TowerStateSnapshot) {
    if tower_state.epoch_id != epoch_id {
        tower_state.handoff_advice_level = 0;
        tower_state.handoff_advice_prompt = None;
    }
    tower_state.epoch_id = epoch_id;
}

fn apply_spec_into_tower_state(spec: ContextSpecPayload, tower_state: &mut TowerStateSnapshot) -> Vec<Message> {
    apply_epoch_into_tower_state(spec.epoch_id, tower_state);
    tower_state.epoch_no = spec.epoch_no;
    tower_state.sealed_layer3_text = spec.sealed_layer3_text;
    tower_state.core_ledger_summary = spec.core_ledger_summary;
    tower_state.pinned_items = spec.pinned_items;
    tower_state.notes = spec.notes;
    tower_state.hot_files = spec.hot_files;
    tower_state.chapter_cards = spec.chapter_cards;
    tower_state.recent_skeletal_history = spec.recent_skeletal_history;
    if spec.last_prefix_blake3.is_some() {
        tower_state.last_prefix_blake3 = spec.last_prefix_blake3;
    }
    if spec.last_canonical_blake3.is_some() {
        tower_state.last_canonical_blake3 = spec.last_canonical_blake3;
    }
    spec.active_messages
}

/// Rebuilds the context of a session (window messages, tower, pins, chapter cards and checkpoints) from its
/// events and content-addressed blobs alone.
pub fn reconstruct_session_context_from_events(
    store: &Store,
    session_id: &SessionId,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    reconstruct_session_context_up_to(store, session_id, None, None)
}

/// The same up to a cut, for a revert. `max_gseq` wins over `max_seq`.
pub fn reconstruct_session_context_up_to(
    store: &Store,
    session_id: &SessionId,
    max_seq: Option<u64>,
    max_gseq: Option<u64>,
) -> Result<ReconstructedSessionContext, RuntimeError> {
    let bounds = EventBounds {
        through_gseq: max_gseq,
        through_seq: if max_gseq.is_none() { max_seq } else { None },
        ..Default::default()
    };
    let (checkpoint_rows, mut last_seq, events) = store.read_with(|conn| {
        let snapshot = conn.unchecked_transaction()?;
        let mut stmt =
            snapshot.prepare("SELECT id, has_applied_writes, epoch_no FROM checkpoint WHERE session_id = ?1")?;
        let rows = stmt.query_map([session_id.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, (row.get::<_, i64>(1)? != 0, row.get::<_, i64>(2)?.max(0) as u64)))
        })?;
        let rows = rows.collect::<Result<BTreeMap<_, _>, _>>()?;
        let (last_seq, events) =
            harness_store::queries::list_context_events_up_to(&snapshot, session_id.as_str(), bounds)?;
        Ok((rows, last_seq, events))
    })?;

    let baseline = find_baseline(store, &events)?;
    let mut replay = Replay::new(store, checkpoint_rows, baseline);
    replay.backfill_carry_over(&events)?;
    for (index, event) in events.into_iter().enumerate() {
        last_seq = last_seq.max(event.seq);
        replay.apply(index, event)?;
    }
    rename_message_aliases(store, session_id, [&mut replay.window, &mut replay.tower.recent_skeletal_history])?;
    Ok(ReconstructedSessionContext {
        session_id: session_id.clone(),
        last_seq,
        completed_turns: replay.completed_turns,
        tower_state: replay.tower,
        window_messages: replay.window,
        checkpoints: replay.checkpoints,
        active_checkpoint_id: replay.active_checkpoint.map(|c| c.checkpoint_id),
        tx_start_checkpoint_id: replay.tx_start_checkpoint.map(|c| c.checkpoint_id),
        last_cache_activity_ms: replay.last_cache_activity_ms,
        last_canonical_input_usage: replay.last_canonical_input_usage,
    })
}

/// The snapshot that a checkpoint or an activation points to.
struct SnapshotRef {
    hash: String,
    is_activation: bool,
    /// The messages before it are not part of the window any more. Never set for a checkpoint.
    resets_window: bool,
}

impl SnapshotRef {
    fn of(event: &EventRecord) -> Option<Self> {
        if !matches!(event.event_type.as_str(), "checkpoint.sealed" | "context.activated") {
            return None;
        }
        match PersistentEvent::decode(&event.event_type, event.payload_json.clone()).ok()? {
            PersistentEvent::CheckpointSealed { context_hash, .. } => {
                Some(Self { hash: context_hash, is_activation: false, resets_window: false })
            }
            PersistentEvent::ContextActivated { reason, context_spec_ref, .. } => {
                Some(Self { hash: context_spec_ref.blake3, is_activation: true, resets_window: reason.resets_window() })
            }
            _ => None,
        }
    }
}

/// The newest snapshot that describes a whole window. The replay does not read the blobs of older events.
struct Baseline {
    index: usize,
    /// Taken when the replay gets to `index`.
    spec: Option<ContextSpecPayload>,
    /// It belongs to an activation: where that has no cache time, there was none.
    is_activation: bool,
}

fn find_baseline(store: &Store, events: &[EventRecord]) -> Result<Option<Baseline>, RuntimeError> {
    for (index, event) in events.iter().enumerate().rev() {
        let Some(snapshot) =
            SnapshotRef::of(event).filter(|snapshot| !snapshot.is_activation || snapshot.resets_window)
        else {
            continue;
        };
        let Some(spec) = load_spec(store, &snapshot.hash)? else {
            continue;
        };
        // A checkpoint without messages is only believed if nothing before it could have put one in the window.
        let is_whole = snapshot.is_activation
            || !spec.active_messages.is_empty()
            || !events[..index].iter().any(|event| {
                matches!(event.event_type.as_str(), "message.finalized" | "checkpoint.sealed" | "context.activated")
            });
        if is_whole {
            return Ok(Some(Baseline { index, spec: Some(spec), is_activation: snapshot.is_activation }));
        }
    }
    Ok(None)
}

/// Where an event stands relative to the baseline. Without a baseline every event is `After`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Before,
    At,
    After,
}

/// The state of a session at the current event of the replay.
struct Replay<'a> {
    store: &'a Store,
    /// Whether files were written since the last one, and the epoch, by checkpoint id.
    checkpoint_rows: BTreeMap<String, (bool, u64)>,
    baseline: Option<Baseline>,
    features: HarnessFeatures,
    completed_turns: u64,
    tower: TowerStateSnapshot,
    window: Vec<Message>,
    checkpoints: Vec<CheckpointEntry>,
    active_checkpoint: Option<CheckpointEntry>,
    tx_start_checkpoint: Option<CheckpointEntry>,
    /// Belongs to the next checkpoint.
    preflight_status: Option<PreflightCompileStatus>,
    last_cache_activity_ms: Option<i64>,
    last_canonical_input_usage: Option<HandoffInputUsage>,
}

impl<'a> Replay<'a> {
    fn new(store: &'a Store, checkpoint_rows: BTreeMap<String, (bool, u64)>, baseline: Option<Baseline>) -> Self {
        Self {
            store,
            checkpoint_rows,
            baseline,
            features: HarnessFeatures::default(),
            completed_turns: 0,
            tower: TowerStateSnapshot::default(),
            window: Vec::new(),
            checkpoints: Vec::new(),
            active_checkpoint: None,
            tx_start_checkpoint: None,
            preflight_status: None,
            last_cache_activity_ms: None,
            last_canonical_input_usage: None,
        }
    }

    /// The baseline can lack the cache time and the two prefix hashes. Takes what is missing, and only that, from the
    /// newest older snapshot that has it.
    fn backfill_carry_over(&mut self, events: &[EventRecord]) -> Result<(), RuntimeError> {
        let Some(Baseline { index, spec: Some(spec), is_activation }) = &self.baseline else {
            return Ok(());
        };
        let mut need_cache_time = !is_activation && spec.last_cache_activity_ms.is_none();
        let mut need_prefix = spec.last_prefix_blake3.is_none();
        let mut need_canonical = spec.last_canonical_blake3.is_none();
        for event in events[..*index].iter().rev() {
            if !(need_cache_time || need_prefix || need_canonical) {
                break;
            }
            let Some(snapshot) = SnapshotRef::of(event) else {
                continue;
            };
            // Not load_spec: that reads the messages as well.
            let older = self.store.get_blob(&snapshot.hash)?;
            let Some(older) = older.and_then(|bytes| serde_json::from_slice::<ContextSpecPayload>(&bytes).ok()) else {
                continue;
            };
            if need_cache_time && (snapshot.resets_window || older.last_cache_activity_ms.is_some()) {
                self.last_cache_activity_ms = older.last_cache_activity_ms;
                need_cache_time = false;
            }
            if need_prefix && older.last_prefix_blake3.is_some() {
                self.tower.last_prefix_blake3 = older.last_prefix_blake3;
                need_prefix = false;
            }
            if need_canonical && older.last_canonical_blake3.is_some() {
                self.tower.last_canonical_blake3 = older.last_canonical_blake3;
                need_canonical = false;
            }
        }
        Ok(())
    }

    fn apply(&mut self, index: usize, event: EventRecord) -> Result<(), RuntimeError> {
        let position = match &self.baseline {
            Some(baseline) if index < baseline.index => Position::Before,
            Some(baseline) if index == baseline.index => Position::At,
            _ => Position::After,
        };
        // The run.started of a bridge can be too short to decode, but it uses up the advice all the same.
        if event.event_type == "run.started" {
            self.tower.handoff_advice_prompt = None;
        }
        // The baseline replaces what these events would add.
        if position == Position::Before
            && matches!(
                event.event_type.as_str(),
                "message.finalized" | "note.recorded" | "pin.changed" | "chapter.sealed"
            )
        {
            return Ok(());
        }
        let Ok(decoded) = PersistentEvent::decode(&event.event_type, event.payload_json) else {
            return Ok(());
        };
        match decoded {
            PersistentEvent::SessionCreated { features, .. } => self.features = features,
            PersistentEvent::RunFinished { .. } => self.completed_turns += 1,
            PersistentEvent::SessionChanged { patch, revision_reason, .. } => {
                self.session_changed(&patch, &revision_reason, position);
            }
            PersistentEvent::PreflightChecked {
                tier1_syntax_passed,
                tier1_syntax_failed,
                tier2_compile_status,
                ..
            } => {
                self.preflight_status =
                    Some(checked_preflight_status(tier1_syntax_passed, tier1_syntax_failed, tier2_compile_status));
            }
            PersistentEvent::MessageFinalized { message_id, role, content_ref, complete, .. } => {
                let msg = decode_message_from_blob(self.store, &message_id, role, event.seq, &content_ref, complete)?;
                match self.window.iter_mut().find(|m| m.id == msg.id) {
                    Some(existing) => *existing = msg,
                    None => self.window.push(msg),
                }
            }
            PersistentEvent::NoteRecorded {
                note_id, kind, task_key, status, content, evidence_seq, is_pinned, ..
            } => {
                let note = LedgerNoteEntry { id: note_id.0, kind, task_key, status, content, evidence_seq, is_pinned };
                match self.tower.notes.iter_mut().find(|n| n.id == note.id) {
                    Some(existing) => *existing = note,
                    None => self.tower.notes.push(note),
                }
            }
            PersistentEvent::PinChanged { target_kind, target_id, pinned, .. } => {
                let tower = std::mem::take(&mut self.tower);
                let mut engine = TowerEngine::from_snapshot(ContextAssemblyConfig::default(), tower);
                engine.toggle_pin(&self.features, &mut self.window, target_kind, &target_id, pinned);
                self.tower = engine.state().clone();
            }
            PersistentEvent::ContextHandoffAdvised { epoch_id, level, .. } if self.tower.epoch_id == epoch_id => {
                let level = if level == "urge" { 2 } else { 1 };
                self.tower.handoff_advice_level = self.tower.handoff_advice_level.max(level);
            }
            PersistentEvent::ChapterSealed { card_ref, .. } => self.chapter_sealed(&card_ref.blake3)?,
            PersistentEvent::ContextActivated { epoch_id, reason, context_spec_ref, .. } => {
                self.context_activated(epoch_id, reason.resets_window(), &context_spec_ref.blake3, position)?;
            }
            PersistentEvent::CheckpointSealed {
                checkpoint_id,
                through_seq,
                context_hash,
                backend_checkpoint_ref,
                file_change_cut,
                is_tx_start,
            } => {
                if position != Position::Before {
                    self.restore_checkpoint_spec(&context_hash, position)?;
                }
                let row = self.checkpoint_rows.get(&checkpoint_id.0);
                let (has_applied_writes, stored_epoch) = row.copied().unwrap_or((false, self.tower.epoch_no));
                let entry = CheckpointEntry {
                    checkpoint_id,
                    through_seq,
                    through_gseq: event.gseq,
                    // The tower is not up to date before the baseline.
                    epoch_no: if position == Position::Before { stored_epoch } else { self.tower.epoch_no },
                    file_change_cut: file_change_cut.parse::<u64>().unwrap_or(0),
                    is_tx_start,
                    context_hash,
                    backend_checkpoint_ref,
                    has_applied_writes,
                    preflight_status: self.preflight_status.take(),
                };
                apply_checkpoint_sealed(
                    &mut self.checkpoints,
                    &mut self.active_checkpoint,
                    &mut self.tx_start_checkpoint,
                    entry,
                );
            }
            _ => {}
        }
        Ok(())
    }

    fn session_changed(&mut self, patch: &Value, reason: &str, position: Position) {
        if reason == "hot_file_upsert" && position != Position::Before {
            // The actor merged the pin into this entry before it stored the event: take it as it is.
            let file = patch.get("hot_file").and_then(|file| HotFileEntry::deserialize(file).ok());
            if let Some(file) = file {
                TowerEngine::apply_hot_file_event(&mut self.tower.hot_files, file);
            }
        } else if reason == "tx_start_marked" {
            if let Some(id) = patch.get("tx_start_checkpoint_id").and_then(Value::as_str) {
                self.mark_tx_start(id);
            }
        }
    }

    fn mark_tx_start(&mut self, checkpoint_id: &str) {
        if let Some(checkpoint) = self.checkpoints.iter_mut().find(|c| c.checkpoint_id.0 == checkpoint_id) {
            checkpoint.is_tx_start = true;
            self.tx_start_checkpoint = Some(checkpoint.clone());
        }
    }

    fn chapter_sealed(&mut self, hash: &str) -> Result<(), RuntimeError> {
        let card = self.store.get_blob(hash)?.and_then(|bytes| serde_json::from_slice::<ChapterCard>(&bytes).ok());
        let cards = &mut self.tower.chapter_cards;
        if let Some(card) = card {
            if !cards.iter().any(|c| c.start_seq == card.start_seq && c.end_seq == card.end_seq) {
                cards.push(card);
            }
        }
        Ok(())
    }

    fn context_activated(
        &mut self,
        epoch_id: EpochId,
        resets_window: bool,
        spec_hash: &str,
        position: Position,
    ) -> Result<(), RuntimeError> {
        if position == Position::Before {
            apply_epoch_into_tower_state(epoch_id, &mut self.tower);
            if resets_window {
                self.forget_open_transaction();
            }
            return Ok(());
        }
        let Some(spec) = self.spec_at(spec_hash, position)? else {
            apply_epoch_into_tower_state(epoch_id, &mut self.tower);
            return Ok(());
        };
        // A squash does not know the usage of its window. That None counts as well: the old number would be wrong.
        if resets_window || spec.last_cache_activity_ms.is_some() {
            self.last_cache_activity_ms = spec.last_cache_activity_ms;
        }
        if resets_window || spec.last_canonical_input_usage.is_some() {
            self.last_canonical_input_usage = spec.last_canonical_input_usage;
        }
        let messages = apply_spec_into_tower_state(spec, &mut self.tower);
        if resets_window {
            self.window = messages;
            self.forget_open_transaction();
        }
        Ok(())
    }

    fn forget_open_transaction(&mut self) {
        self.tx_start_checkpoint = None;
        self.preflight_status = None;
    }

    fn restore_checkpoint_spec(&mut self, spec_hash: &str, position: Position) -> Result<(), RuntimeError> {
        let Some(spec) = self.spec_at(spec_hash, position)? else {
            return Ok(());
        };
        if spec.last_cache_activity_ms.is_some() {
            self.last_cache_activity_ms = spec.last_cache_activity_ms;
        }
        self.last_canonical_input_usage = spec.last_canonical_input_usage;
        let tx_start = spec.tx_start_checkpoint_id.clone();
        let messages = apply_spec_into_tower_state(spec, &mut self.tower);
        if !messages.is_empty() || self.window.is_empty() {
            self.window = messages;
        }
        if let Some(id) = tx_start {
            self.mark_tx_start(id.as_str());
        }
        Ok(())
    }

    fn spec_at(&mut self, hash: &str, position: Position) -> Result<Option<ContextSpecPayload>, RuntimeError> {
        match &mut self.baseline {
            Some(baseline) if position == Position::At => Ok(baseline.spec.take()),
            _ => load_spec(self.store, hash),
        }
    }
}

/// Stored snapshots never change, so messages whose id was repaired later get their valid id here.
fn rename_message_aliases(
    store: &Store,
    session_id: &SessionId,
    lists: [&mut Vec<Message>; 2],
) -> Result<(), RuntimeError> {
    let aliases: BTreeMap<String, String> = store.read_with(|conn| {
        let mut query = conn.prepare("SELECT duplicate_id,canonical_id FROM message_alias WHERE session_id=?1")?;
        let rows = query.query_map([session_id.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })?;
    for messages in lists {
        let mut seen = BTreeSet::new();
        for message in messages.iter_mut() {
            if let Some(id) = aliases.get(message.id.as_str()) {
                message.id = MessageId::new(id);
            }
        }
        messages.retain(|message| seen.insert(message.id.clone()));
    }
    Ok(())
}
