//! Session roots + typed event references + block-level image/artifact refs.
//! Never follow a path, hash-looking string or URL embedded in user/tool text.
use super::{is_link, Check, Counts, Stop, MIB};
use harness_context::ChapterCard;
use harness_runtime::ContextSpecPayload;
use harness_store::{is_bare_blake3_hex, BlobStorageKind, Store};
use harness_types::{BlobRef, Block, Message, PersistentEvent};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
};

const MAX_REFS: usize = 131_072;
const MAX_BLOB: u64 = 16 * MIB;
const MAX_BYTES: u64 = 512 * MIB;
const MAX_REPLAY_BYTES: u64 = 128 * MIB;

// Only durable relationships. file_workset.current_blob_hash, for example,
// actually holds a short revision label, not a content-addressed reference.
const ROOTS: &str = "
    SELECT body_hash FROM message WHERE session_id=?1
    UNION ALL SELECT canonical_bytes_hash FROM message WHERE session_id=?1 AND canonical_bytes_hash IS NOT NULL
    UNION ALL SELECT body_hash FROM artifact WHERE session_id=?1
    UNION ALL SELECT context_spec_hash FROM checkpoint WHERE session_id=?1
    UNION ALL SELECT b.blob_hash FROM checkpoint c JOIN checkpoint_blob b ON b.checkpoint_id=c.id WHERE c.session_id=?1
    UNION ALL SELECT b.binding_hash FROM checkpoint c JOIN backend_checkpoint b ON b.checkpoint_id=c.id WHERE c.session_id=?1
    UNION ALL SELECT b.blob_hash FROM event e JOIN event_blob b ON b.event_id=e.event_id WHERE e.stream_id=?1
    UNION ALL SELECT blob_hash FROM attachment WHERE session_id=?1
    UNION ALL SELECT content_hash FROM inbox WHERE session_id=?1
    UNION ALL SELECT blob_hash FROM evidence_handle WHERE session_id=?1
    UNION ALL SELECT state_hash FROM projection_checkpoint WHERE stream_id=?1
    UNION ALL SELECT t.args_hash FROM run r JOIN tool_call t ON t.run_id=r.id WHERE r.session_id=?1
    UNION ALL SELECT t.result_hash FROM run r JOIN tool_call t ON t.run_id=r.id WHERE r.session_id=?1 AND t.result_hash IS NOT NULL
    UNION ALL SELECT f.before_blob_hash FROM event e JOIN file_change f ON f.prepared_gseq=e.gseq
        WHERE e.stream_id=?1 AND f.before_blob_hash IS NOT NULL
    UNION ALL SELECT f.after_blob_hash FROM event e JOIN file_change f ON f.prepared_gseq=e.gseq
        WHERE e.stream_id=?1 AND f.after_blob_hash IS NOT NULL
    LIMIT ?2";

#[derive(Default, Clone, Copy, PartialEq)]
enum Kind {
    #[default]
    Raw,
    Spec,
    Message,
    PlainText,
    Chapter,
}
#[derive(Default)]
struct Expected {
    kind: Kind,
    bytes: Option<u64>,
    reads: u64,
}
#[derive(Default)]
struct Inventory {
    refs: BTreeMap<String, Expected>,
    edges: usize,
}
impl Inventory {
    fn add(&mut self, hash: &str, kind: Kind, bytes: Option<u64>) -> Check<()> {
        self.edges += 1;
        if self.edges > MAX_REFS {
            return Err(Stop::Partial("budget"));
        }
        if !is_bare_blake3_hex(hash) {
            return Err(Stop::Partial("bad_reference"));
        }
        let expected = self.refs.entry(hash.to_owned()).or_default();
        if kind != Kind::Raw {
            if expected.kind != Kind::Raw && expected.kind != kind {
                return Err(Stop::Partial("bad_reference"));
            }
            expected.kind = kind;
            expected.reads += 1;
        }
        if let Some(n) = bytes {
            if expected.bytes.replace(n).is_some_and(|prev| prev != n) {
                return Err(Stop::Partial("bad_reference"));
            }
        }
        Ok(())
    }
    fn reference(&mut self, r: &BlobRef, kind: Kind) -> Check<()> {
        if r.blake3.get(..8) != Some(r.rev_short.as_str()) {
            return Err(Stop::Partial("bad_reference"));
        }
        self.add(&r.blake3, kind, Some(r.bytes))
    }
    fn blocks(&mut self, blocks: &[Block]) -> Check<()> {
        for block in blocks {
            match block {
                Block::Image { blob, .. } => self.reference(blob, Kind::Raw)?,
                Block::ToolResult {
                    artifact_ref,
                    images,
                    ..
                } => {
                    if let Some(r) = artifact_ref {
                        self.reference(r, Kind::Raw)?
                    }
                    for image in images {
                        self.reference(&image.blob, Kind::Raw)?
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn message(&mut self, msg: &Message) -> Check<()> {
        if let Some(r) = &msg.canonical_bytes_ref {
            self.reference(r, Kind::Raw)?
        }
        self.blocks(&msg.blocks)
    }
    fn message_ref(&mut self, body: &BlobRef) -> Check<()> {
        let kind = match body.media_type.as_str() {
            "text/plain" => Kind::PlainText,
            "application/json" => Kind::Message,
            _ => return Err(Stop::Partial("invalid_message")),
        };
        self.reference(body, kind)
    }
    fn event(&mut self, kind: &str, data: Value, seq: u64) -> Check<()> {
        // Only named protocol fields, never a recursive walk of untrusted JSON.
        for key in [
            "budget_ref",
            "segment_ref",
            "unfinished_ref",
            "args_ref",
            "result_ref",
            "unified_diff_ref",
            "body_ref",
            "artifact_ref",
            "detail_ref",
            "output_ref",
            "output_meta_ref",
        ] {
            if let Some(value) = data
                .get(key)
                .filter(|v| v.is_object() && v.get("blake3").is_some())
            {
                let r = serde_json::from_value::<BlobRef>(value.clone())
                    .map_err(|_| Stop::Partial("bad_reference"))?;
                self.reference(&r, Kind::Raw)?;
            }
        }
        if kind == "input.enqueued" {
            for key in ["content_ref", "model_content_ref", "display_content_ref"] {
                if let Some(value) = data.get(key).filter(|v| !v.is_null()) {
                    let r = serde_json::from_value::<BlobRef>(value.clone())
                        .map_err(|_| Stop::Partial("bad_reference"))?;
                    self.message_ref(&r)?;
                }
            }
        }
        if let Some(outputs) = data["output_refs"].as_array() {
            for value in outputs {
                if let Some(hash) = value.as_str() {
                    self.add(hash, Kind::Raw, None)?;
                } else {
                    let r = serde_json::from_value::<BlobRef>(value.clone())
                        .map_err(|_| Stop::Partial("bad_reference"))?;
                    self.reference(&r, Kind::Raw)?;
                }
            }
        }
        if !matches!(
            kind,
            "message.finalized" | "chapter.sealed" | "context.activated" | "checkpoint.sealed"
        ) {
            return Ok(());
        }
        // The live reducer can silently ignore malformed legacy payloads.
        // Reject such a cut instead of certifying that fallback as a replay.
        let ev = serde_json::from_value::<PersistentEvent>(json!({"type":kind,"data":data}))
            .map_err(|_| Stop::Partial("invalid_event"))?;
        match ev {
            PersistentEvent::MessageFinalized { content_ref, .. } => self.message_ref(&content_ref),
            PersistentEvent::ContextActivated {
                context_spec_ref, ..
            } => self.reference(&context_spec_ref, Kind::Spec),
            PersistentEvent::ChapterSealed { card_ref, .. } => {
                self.reference(&card_ref, Kind::Chapter)
            }
            PersistentEvent::CheckpointSealed {
                context_hash,
                through_seq,
                ..
            } if through_seq == seq => self.add(&context_hash, Kind::Spec, None),
            _ => Err(Stop::Partial("invalid_event")),
        }
    }
}

enum Problem {
    Missing,
    Evicted,
    Corrupt,
    Unreadable,
    Budget,
}

fn blob(
    store: &Store,
    hash: &str,
    expected: &Expected,
    remaining: &mut u64,
    replay: &mut u64,
) -> Result<Vec<u8>, Problem> {
    use Problem::*;
    let meta = store
        .get_blob_meta(hash)
        .map_err(|_| Unreadable)?
        .ok_or(Missing)?;
    let size = meta.blob_ref.bytes;
    if meta.storage == BlobStorageKind::Evicted {
        return Err(Evicted);
    }
    if expected.bytes.is_some_and(|n| n != size) || meta.blob_ref.rev_short != hash[..8] {
        return Err(Corrupt);
    }
    if size > MAX_BLOB {
        return Err(Budget);
    }
    *remaining = remaining.checked_sub(size).ok_or(Budget)?;
    *replay = replay
        .checked_sub(size.saturating_mul(expected.reads))
        .ok_or(Budget)?;
    let data = match meta.storage {
        BlobStorageKind::Inline => {
            let exact=store.read_with(|db|Ok(db.query_row(
                "SELECT octet_length(inline_data)=byte_len AND relpath IS NULL FROM blob WHERE hash=?1",
                [hash], |r|r.get::<_,bool>(0))?)).map_err(|_|Unreadable)?;
            if !exact {
                return Err(Corrupt);
            }
            store
                .get_blob(hash)
                .map_err(|_| Unreadable)?
                .ok_or(Missing)?
        }
        BlobStorageKind::File => {
            let dir = store.root_dir().join("blobs");
            let path = dir.join(hash);
            let classify = |e: io::Error| {
                if e.kind() == io::ErrorKind::NotFound {
                    Missing
                } else {
                    Unreadable
                }
            };
            if meta.relpath.as_deref() != Some(format!("blobs/{hash}").as_str()) {
                return Err(Corrupt);
            }
            let root_meta = fs::symlink_metadata(&dir).map_err(classify)?;
            if !root_meta.is_dir() || is_link(&root_meta) {
                return Err(Unreadable);
            }
            let m = fs::symlink_metadata(&path).map_err(classify)?;
            if !m.is_file() || is_link(&m) {
                return Err(Unreadable);
            }
            if m.len() != size {
                return Err(Corrupt);
            }
            let mut bytes = Vec::new();
            fs::File::open(path)
                .map_err(classify)?
                .take(size + 1)
                .read_to_end(&mut bytes)
                .map_err(classify)?;
            bytes
        }
        BlobStorageKind::Evicted => return Err(Evicted),
    };
    if data.len() as u64 != size || BlobRef::from_bytes(&data, "").blake3 != hash {
        return Err(Corrupt);
    }
    Ok(data)
}

fn nested_refs(kind: Kind, bytes: &[u8], extra: &mut Inventory) -> Check<()> {
    match kind {
        Kind::Spec => {
            let spec = serde_json::from_slice::<ContextSpecPayload>(bytes)
                .map_err(|_| Stop::Partial("invalid_context"))?;
            for msg in spec
                .active_messages
                .iter()
                .chain(&spec.recent_skeletal_history)
            {
                extra.message(msg)?
            }
        }
        Kind::Message => {
            if let Ok(msg) = serde_json::from_slice::<Message>(bytes) {
                extra.message(&msg)?
            } else if let Ok(blocks) = serde_json::from_slice::<Vec<Block>>(bytes) {
                extra.blocks(&blocks)?
            } else {
                return Err(Stop::Partial("invalid_message"));
            }
        }
        Kind::PlainText => {
            std::str::from_utf8(bytes).map_err(|_| Stop::Partial("invalid_message"))?;
        }
        Kind::Chapter => {
            serde_json::from_slice::<ChapterCard>(bytes)
                .map_err(|_| Stop::Partial("invalid_chapter"))?;
        }
        Kind::Raw => {}
    }
    Ok(())
}

pub(super) fn verify(store: &Store, sid: &str, last_seq: u64, counts: &mut Counts) -> Check<()> {
    let mut inventory = Inventory::default();
    let hashes = store.read_with(|db| {
        let mut stmt = db.prepare(ROOTS)?;
        let rows = stmt.query_map((sid, MAX_REFS + 1), |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    for hash in hashes {
        inventory.add(&hash, Kind::Raw, None)?
    }
    // list_events expands compacted message.part boundaries; a gap in the
    // logical stream is a failed drill even if the latest snapshot survived.
    let mut gseq = 0;
    loop {
        let page = store.list_events(sid, counts.events, 32)?;
        if page.is_empty() {
            break;
        }
        for event in page {
            if event.seq != counts.events + 1
                || event.seq > last_seq
                || event.gseq <= gseq
                || event.event_version != 1
            {
                return Err(Stop::Partial("event_sequence"));
            }
            inventory.event(&event.event_type, event.payload_json, event.seq)?;
            counts.events = event.seq;
            gseq = event.gseq;
        }
    }
    if counts.events != last_seq {
        return Err(Stop::Partial("event_sequence"));
    }
    let (mut remaining, mut replay) = (MAX_BYTES, MAX_REPLAY_BYTES);
    let mut checked = BTreeMap::<String, Option<u64>>::new();
    while !inventory.refs.is_empty() {
        let roots = std::mem::take(&mut inventory.refs);
        for (hash, expected) in roots {
            if let Some(&size) = checked.get(&hash) {
                if size.is_some() && expected.bytes.is_some() && expected.bytes != size {
                    return Err(Stop::Partial("bad_reference"));
                }
                continue;
            }
            // A nested and a relational reference to the same missing body
            // must count as one failure, not two independent missing files.
            checked.insert(hash.clone(), None);
            match blob(store, &hash, &expected, &mut remaining, &mut replay) {
                Ok(data) => {
                    nested_refs(expected.kind, &data, &mut inventory)?;
                    checked.insert(hash, Some(data.len() as u64));
                    counts.blobs += 1;
                    counts.blob_bytes += data.len() as u64;
                }
                Err(Problem::Missing) => counts.missing += 1,
                Err(Problem::Evicted) => counts.evicted += 1,
                Err(Problem::Corrupt) => counts.corrupt += 1,
                Err(Problem::Unreadable) => counts.unreadable += 1,
                Err(Problem::Budget) => return Err(Stop::Partial("budget")),
            }
        }
    }
    if counts.missing + counts.evicted + counts.corrupt + counts.unreadable > 0 {
        return Err(Stop::Partial("blobs"));
    }
    Ok(())
}
