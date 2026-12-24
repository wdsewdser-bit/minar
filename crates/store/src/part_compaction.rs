//! Durable message.part compaction and lossless logical event boundaries.
use crate::{EventRecord, StoreError};
use harness_types::{EventId, OperationId, RunId, StreamId};
use rusqlite::{types::ValueRef, Connection, OptionalExtension, Row, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeSet;

const TEXT_BYTES: usize = 32 * 1024;
/// Legacy replay rejects a single row larger than this wire budget.
pub const REPLAY_ROW_BYTES: usize = 192 * 1024;
const GROUP_ROWS: usize = 1024;
const FROM: &str = "coalesced_from_gseq";

type Result<T> = std::result::Result<T, StoreError>;

fn corrupt() -> StoreError {
    rusqlite::Error::InvalidQuery.into()
}

/// Shared replay/storage merge. Keep all identity fields of the last event except
/// display time, which uses the first part (the original per-part times are retained on disk).
pub fn coalesce_part(previous: &mut Value, next: &Value) -> bool {
    if previous["type"] != "message.part"
        || next["type"] != "message.part"
        || ["stream_id", "run_id", "event_version", "operation_id"].iter().any(|k| previous[*k] != next[*k])
        || number(previous, "seq").and_then(|x| x.checked_add(1)) != number(next, "seq")
        || number(next, "seq").is_none()
    {
        return false;
    }
    let (Some(a), Some(b)) = (previous["data"].as_object(), next["data"].as_object()) else {
        return false;
    };
    let (Some(head), Some(tail)) = (a.get("text").and_then(Value::as_str), b.get("text").and_then(Value::as_str))
    else {
        return false;
    };
    let extra = |key: &String| key == "text" || key == FROM;
    if head.len() + tail.len() > TEXT_BYTES
        || a.keys().filter(|k| !extra(k)).count() != b.keys().filter(|k| !extra(k)).count()
        || b.iter().any(|(k, v)| !extra(k) && a.get(k) != Some(v))
    {
        return false;
    }
    let text = format!("{head}{tail}");
    let from = a.get(FROM).unwrap_or(&previous["gseq"]).clone();
    let at_ms = previous["at_ms"].clone();
    *previous = next.clone();
    previous["data"]["text"] = json!(text);
    previous["data"][FROM] = from;
    previous["at_ms"] = at_ms;
    true
}

fn fits_storage_wire_budget(previous: &Value, next: &Value) -> Result<bool> {
    let head = previous["data"]["text"].as_str().ok_or_else(corrupt)?;
    // Include the full next envelope and reserve space for the range marker.
    // JSON control characters can occupy six wire bytes per UTF-8 byte.
    let base = serde_json::to_vec(next)?.len().saturating_add(64);
    if base.saturating_add(head.len().saturating_mul(6)) <= REPLAY_ROW_BYTES {
        return Ok(true);
    }
    Ok(base.saturating_add(serde_json::to_vec(head)?.len()) <= REPLAY_ROW_BYTES)
}

fn number(event: &Value, key: &str) -> Option<u64> {
    event[key].as_str()?.parse().ok()
}

#[derive(Debug)]
struct Boundary {
    gseq: u64,
    seq: u64,
    end: usize,
    at_ms: i64,
    id: String,
}

fn put(mut n: u64, into: &mut Vec<u8>) {
    while n >= 128 {
        into.push((n as u8) | 128);
        n >>= 7;
    }
    into.push(n as u8);
}

fn get(input: &mut &[u8]) -> Result<u64> {
    let mut n = 0;
    for shift in (0..64).step_by(7) {
        let (&b, rest) = input.split_first().ok_or_else(corrupt)?;
        *input = rest;
        if shift == 63 && b > 1 {
            return Err(corrupt());
        }
        n |= u64::from(b & 127) << shift;
        if b < 128 {
            return Ok(n);
        }
    }
    Err(corrupt())
}

fn signed(n: i64) -> u64 {
    ((n as u64) << 1) ^ ((n >> 63) as u64)
}
fn unsigned(n: u64) -> i64 {
    ((n >> 1) as i64) ^ -((n & 1) as i64)
}

// v1: group count; first gseq in payload, first seq derived from last and count;
// all gseqs are adjacent too, so a subscription spanning streams preserves order.
// Per part: UTF-8 byte length, zigzag timestamp delta from the last row's time;
// all but the last additionally have length-prefixed original event IDs.
fn encode(parts: &[Boundary]) -> Vec<u8> {
    let last = parts.last().expect("nonempty group");
    let mut bytes = vec![1];
    put(parts.len() as u64, &mut bytes);
    let mut end = 0;
    for (i, part) in parts.iter().enumerate() {
        put((part.end - end) as u64, &mut bytes);
        put(signed(part.at_ms.wrapping_sub(last.at_ms)), &mut bytes);
        if i + 1 < parts.len() {
            put(part.id.len() as u64, &mut bytes);
            bytes.extend_from_slice(part.id.as_bytes());
        }
        end = part.end;
    }
    bytes
}

fn decode(event: &Value, mut bytes: &[u8]) -> Result<Vec<Boundary>> {
    if bytes.first() != Some(&1) {
        return Err(corrupt());
    }
    bytes = &bytes[1..];
    let count = get(&mut bytes)?;
    if !(2..=GROUP_ROWS as u64).contains(&count) {
        return Err(corrupt());
    }
    let gseq = number(event, "gseq").and_then(|n| n.checked_sub(count - 1)).ok_or_else(corrupt)?;
    let seq = number(event, "seq").and_then(|n| n.checked_sub(count - 1)).ok_or_else(corrupt)?;
    if event["data"][FROM].as_str().and_then(|v| v.parse().ok()) != Some(gseq) {
        return Err(corrupt());
    }
    let last_at = event["at_ms"].as_i64().ok_or_else(corrupt)?;
    let mut end = 0usize;
    let mut parts = Vec::with_capacity(count as usize);
    for i in 0..count {
        end = end.checked_add(usize::try_from(get(&mut bytes)?).map_err(|_| corrupt())?).ok_or_else(corrupt)?;
        let at_ms = last_at.wrapping_add(unsigned(get(&mut bytes)?));
        let id = if i + 1 == count {
            event["event_id"].as_str().ok_or_else(corrupt)?.to_owned()
        } else {
            let len = usize::try_from(get(&mut bytes)?).map_err(|_| corrupt())?;
            if len > bytes.len() {
                return Err(corrupt());
            }
            let (id, rest) = bytes.split_at(len);
            bytes = rest;
            std::str::from_utf8(id).map_err(|_| corrupt())?.to_owned()
        };
        parts.push(Boundary { gseq: gseq + i, seq: seq + i, end, at_ms, id });
    }
    if !bytes.is_empty() || event["data"]["text"].as_str().is_none_or(|s| s.len() != end) {
        return Err(corrupt());
    }
    Ok(parts)
}

#[derive(Clone, Copy, Default)]
pub struct EventBounds {
    pub after_seq: u64,
    pub through_seq: Option<u64>,
    pub after_gseq: u64,
    pub through_gseq: Option<u64>,
}

impl EventBounds {
    fn includes(self, seq: u64, gseq: u64) -> bool {
        seq > self.after_seq
            && gseq > self.after_gseq
            && self.through_seq.is_none_or(|n| seq <= n)
            && self.through_gseq.is_none_or(|n| gseq <= n)
    }
}

/// Clip to logical boundaries. Expanded envelopes are built only as the caller
/// consumes them (e.g. a one-event page never clones the rest of a packed group).
pub fn slice_event(mut event: Value, meta: Option<&[u8]>, bounds: EventBounds, raw: bool) -> Result<EventSlices> {
    let Some(meta) = meta else {
        let keep =
            bounds.includes(number(&event, "seq").ok_or_else(corrupt)?, number(&event, "gseq").ok_or_else(corrupt)?);
        return Ok(EventSlices::Single(keep.then_some(event)));
    };
    let parts = decode(&event, meta)?;
    let first = parts.partition_point(|p| p.seq <= bounds.after_seq || p.gseq <= bounds.after_gseq);
    let last = parts.partition_point(|p| {
        bounds.through_seq.is_none_or(|n| p.seq <= n) && bounds.through_gseq.is_none_or(|n| p.gseq <= n)
    });
    if first >= last {
        return Ok(EventSlices::Single(None));
    }
    let body = event["data"]["text"].take();
    Ok(EventSlices::Packed(PackedSlices { event, body, parts, next: first, end: last, raw }))
}

pub enum EventSlices {
    Single(Option<Value>),
    Packed(PackedSlices),
}

pub struct PackedSlices {
    event: Value,
    body: Value,
    parts: Vec<Boundary>,
    next: usize,
    end: usize,
    raw: bool,
}

impl Iterator for EventSlices {
    type Item = Result<Value>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Single(event) => event.take().map(Ok),
            Self::Packed(p) if p.next < p.end => {
                let start = p.next;
                let end = if p.raw { start + 1 } else { p.end };
                p.next = end;
                Some(p.envelope(start, end))
            }
            Self::Packed(_) => None,
        }
    }
}

impl PackedSlices {
    fn envelope(&self, start: usize, end: usize) -> Result<Value> {
        let initial = &self.parts[start];
        let final_part = &self.parts[end - 1];
        let offset = start.checked_sub(1).map_or(0, |i| self.parts[i].end);
        let text = self.body.as_str().and_then(|s| s.get(offset..final_part.end)).ok_or_else(corrupt)?;
        let mut value = self.event.clone();
        value["seq"] = json!(final_part.seq.to_string());
        value["gseq"] = json!(final_part.gseq.to_string());
        value["event_id"] = json!(final_part.id);
        value["at_ms"] = json!(initial.at_ms);
        value["data"]["text"] = json!(text);
        if end - start > 1 {
            value["data"][FROM] = json!(initial.gseq.to_string());
        } else {
            value["data"].as_object_mut().ok_or_else(corrupt)?.remove(FROM);
        }
        Ok(value)
    }
}

pub(crate) const EVENT_COLS: &str =
    "gseq,event_id,stream_id,seq,type,event_version,at_ms,operation_id,run_id,payload_json,part_boundaries";

pub(crate) fn read_event(row: &Row<'_>) -> Result<(Value, Option<Vec<u8>>)> {
    let data: String = row.get(9)?;
    let data: Value = serde_json::from_str(&data)?;
    Ok((
        json!({"gseq":row.get::<_,u64>(0)?.to_string(),"event_id":row.get::<_,String>(1)?,
        "stream_id":row.get::<_,String>(2)?,"seq":row.get::<_,u64>(3)?.to_string(),
        "type":row.get::<_,String>(4)?,"event_version":row.get::<_,u32>(5)?,"at_ms":row.get::<_,i64>(6)?,
        "operation_id":row.get::<_,Option<String>>(7)?,"run_id":row.get::<_,Option<String>>(8)?,"data":data}),
        row.get(10)?,
    ))
}

/// Adds the logical events of one row to `out`, up to `limit` records in total. Only a packed row
/// needs the JSON envelope that `slice_event` clips.
pub(crate) fn push_records(
    row: &Row<'_>,
    bounds: EventBounds,
    raw: bool,
    limit: usize,
    out: &mut Vec<EventRecord>,
) -> Result<()> {
    if row.get_ref(10)? != ValueRef::Null {
        let (event, meta) = read_event(row)?;
        for event in slice_event(event, meta.as_deref(), bounds, raw)?.take(limit.saturating_sub(out.len())) {
            out.push(record(event?)?);
        }
        return Ok(());
    }
    let (gseq, seq) = (row.get(0)?, row.get(3)?);
    if out.len() < limit && bounds.includes(seq, gseq) {
        out.push(EventRecord {
            gseq,
            event_id: EventId::new(row.get::<_, String>(1)?),
            stream_id: StreamId::new(row.get::<_, String>(2)?),
            seq,
            event_type: row.get(4)?,
            event_version: row.get(5)?,
            at_ms: row.get(6)?,
            operation_id: row.get::<_, Option<String>>(7)?.map(OperationId::new),
            run_id: row.get::<_, Option<String>>(8)?.map(RunId::new),
            payload_json: serde_json::from_str(row.get_ref(9)?.as_str().map_err(rusqlite::Error::from)?)?,
        });
    }
    Ok(())
}

pub(crate) fn record(mut event: Value) -> Result<EventRecord> {
    let string = |k: &str| event[k].as_str().map(str::to_owned).ok_or_else(corrupt);
    Ok(EventRecord {
        gseq: number(&event, "gseq").ok_or_else(corrupt)?,
        event_id: EventId::new(string("event_id")?),
        stream_id: StreamId::new(string("stream_id")?),
        seq: number(&event, "seq").ok_or_else(corrupt)?,
        event_type: string("type")?,
        event_version: event["event_version"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(corrupt)?,
        at_ms: event["at_ms"].as_i64().ok_or_else(corrupt)?,
        operation_id: event["operation_id"].as_str().map(OperationId::new),
        run_id: event["run_id"].as_str().map(RunId::new),
        payload_json: event["data"].take(),
    })
}

/// Find an inclusive turn start. A window is unnecessary unless at least one earlier
/// turn exists. Also keep an open/overlapping run and its owning queued input intact.
pub fn recent_window(
    c: &Connection,
    session: &str,
    cut: u64,
    keep_open: bool,
    turns: usize,
) -> Result<Option<(u64, u64)>> {
    let mut q = c.prepare_cached(
        "SELECT seq,gseq FROM event INDEXED BY event_stream_gseq
        WHERE stream_id=?1 AND gseq<=?2 AND type='input.enqueued'
        ORDER BY gseq DESC LIMIT ?3 OFFSET ?4",
    )?;
    let mut rows = q.query((session, cut, 2, turns.saturating_sub(1)))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let (mut seq, mut gseq): (u64, u64) = (row.get(0)?, row.get(1)?);
    if rows.next()?.is_none() {
        return Ok(None);
    }
    if keep_open {
        // Keep the run crossing the start and any earlier queued input used by a visible run.
        let older: Option<(u64, u64)> = c
            .query_row(
                "WITH prior AS (
            SELECT seq,gseq,type,payload_json FROM event INDEXED BY event_stream_gseq
            WHERE stream_id=?1 AND gseq<?3 AND type IN ('run.started','run.finished')
            ORDER BY gseq DESC LIMIT 1
        ), runs AS (
            SELECT seq,gseq,payload_json FROM prior WHERE type='run.started'
            UNION ALL SELECT seq,gseq,payload_json FROM event INDEXED BY event_stream_gseq
            WHERE stream_id=?1 AND gseq BETWEEN ?3 AND ?2 AND type='run.started'
        ), candidates AS (
            SELECT seq,gseq FROM runs WHERE gseq<?3
            UNION ALL SELECT seq,gseq FROM event INDEXED BY event_stream_gseq
            WHERE stream_id=?1 AND gseq<?3 AND type='input.enqueued'
              AND json_extract(payload_json,'$.input_id') IN (
                SELECT ids.value FROM runs, json_each(runs.payload_json,'$.input_ids') AS ids
              )
        ) SELECT seq,gseq FROM candidates ORDER BY gseq LIMIT 1",
                (session, cut, gseq),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some(older) = older {
            (seq, gseq) = older;
        }
    }
    Ok(Some((seq, gseq)))
}

/// Last logical gseq at/before a session revision, even if that event is now packed.
pub fn gseq_at_seq(c: &Connection, sid: &str, seq: u64) -> Result<u64> {
    let seq = i64::try_from(seq).unwrap_or(i64::MAX);
    // Compact groups contain contiguous gseqs and seqs; only their end row
    // can straddle the cut. Evaluate the candidate and fallback in one snapshot.
    let mut q = c.prepare_cached("WITH next AS (
        SELECT gseq,seq,CASE WHEN part_boundaries IS NOT NULL THEN CAST(json_extract(payload_json,'$.coalesced_from_gseq') AS INTEGER) END AS first
        FROM event WHERE stream_id=?1 AND seq>=?2 ORDER BY seq LIMIT 1)
        SELECT COALESCE((SELECT CASE WHEN seq=?2 OR seq-?2<=gseq-first THEN gseq-(seq-?2) END FROM next),
            (SELECT gseq FROM event WHERE stream_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT 1),0)")?;
    Ok(q.query_row((sid, seq), |r| r.get(0))?)
}

fn load_event(c: &Connection, gseq: u64) -> Result<(Value, Option<Vec<u8>>)> {
    let mut q = c.prepare_cached(&format!("SELECT {EVENT_COLS} FROM event WHERE gseq=?1"))?;
    let mut rows = q.query([gseq])?;
    read_event(rows.next()?.ok_or_else(corrupt)?)
}

pub fn first_seq(seq: u64, gseq: u64, packed: bool, data: &Value) -> Result<u64> {
    if !packed {
        return Ok(seq);
    }
    let start: u64 = data[FROM].as_str().and_then(|x| x.parse().ok()).ok_or_else(corrupt)?;
    gseq.checked_sub(start).and_then(|delta| seq.checked_sub(delta)).ok_or_else(corrupt)
}

/// Read compact headers rather than all texts to validate logical evidence seqs.
pub fn session_seqs(c: &Connection, sid: &str, through: u64) -> Result<BTreeSet<u64>> {
    let through = i64::try_from(through).unwrap_or(i64::MAX);
    let mut q = c.prepare_cached("SELECT seq,gseq,CASE WHEN part_boundaries IS NOT NULL THEN CAST(json_extract(payload_json,'$.coalesced_from_gseq') AS INTEGER) END FROM event
        WHERE stream_id=?1 AND (seq<=?2 OR seq=(SELECT min(seq) FROM event WHERE stream_id=?1 AND seq>?2))")?;
    let mut rows = q.query((sid, through))?;
    let mut found = BTreeSet::new();
    while let Some(r) = rows.next()? {
        let end: u64 = r.get(0)?;
        let gseq: u64 = r.get(1)?;
        let start = r
            .get::<_, Option<u64>>(2)?
            .map_or(Some(end), |a| gseq.checked_sub(a).and_then(|d| end.checked_sub(d)))
            .ok_or_else(corrupt)?;
        found.extend(start..=end.min(through as u64));
    }
    Ok(found)
}

pub fn floor(c: &Connection, fallback: u64) -> Result<u64> {
    Ok(c.query_row("SELECT COALESCE((SELECT CASE WHEN part_boundaries IS NULL THEN gseq ELSE CAST(json_extract(payload_json,'$.coalesced_from_gseq') AS INTEGER) END FROM event ORDER BY gseq LIMIT 1),?1)",[fallback],|r|r.get(0))?)
}

const MARK_PENDING: &str = "INSERT OR IGNORE INTO part_compaction_pending(stream_id,run_id)
    SELECT ?1,?2 WHERE (SELECT min(gseq) FROM event INDEXED BY event_run WHERE run_id=?2 AND stream_id=?1 AND type='run.started') >
    (SELECT CAST(value_json AS INTEGER) FROM meta WHERE key='part_compaction_start')";

/// Register only once a durable part has been written, in that very transaction.
pub fn mark_pending(tx: &Transaction<'_>, sid: &str, run: &str) -> Result<()> {
    tx.execute(MARK_PENDING, (sid, run))?;
    Ok(())
}

/// Fold one page of a finished turn. Commit, then call again from the returned position until it is
/// `None`: a long turn has tens of thousands of rows, and every other write waits for the transaction.
/// The mark goes with the last page, so a restart in between starts over and skips what is folded.
pub fn compact_pending(tx: &Transaction<'_>, sid: &str, run: &str, after: u64) -> Result<Option<u64>> {
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM part_compaction_pending WHERE stream_id=?1 AND run_id=?2)",
        (sid, run),
        |r| r.get(0),
    )?;
    if !pending {
        return Ok(None);
    }
    let terminal: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished')",
        (sid, run),
        |r| r.get(0),
    )?;
    if !terminal {
        return Ok(None);
    }
    let (_, next) = compact_page(tx, sid, run, after)?;
    if next.is_none() {
        tx.execute("DELETE FROM part_compaction_pending WHERE stream_id=?1 AND run_id=?2", (sid, run))?;
    }
    Ok(next)
}

pub fn pending_runs(c: &Connection) -> Result<Vec<(String, String)>> {
    let mut q = c.prepare("SELECT stream_id,run_id FROM part_compaction_pending ORDER BY stream_id,run_id")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub fn pending_runs_for(c: &Connection, stream: Option<&str>) -> Result<Vec<(String, String)>> {
    let Some(sid) = stream else {
        return pending_runs(c);
    };
    let mut q = c.prepare("SELECT stream_id,run_id FROM part_compaction_pending WHERE stream_id=?1 ORDER BY run_id")?;
    let rows = q.query_map([sid], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Explicit offline entry point bypasses the rollout watermark, never called at startup.
pub fn historical_runs(c: &Connection) -> Result<Vec<(String, String)>> {
    let mut q=c.prepare("SELECT DISTINCT stream_id,run_id FROM event WHERE type='run.finished' AND run_id IS NOT NULL ORDER BY stream_id,run_id")?;
    let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

// Both real FKs and logical pointers to an event. Numeric cursors inside
// arbitrary payloads can still resolve through the logical boundary map.
// checkpoint_gseq is generated from attributed/completed/prepared_gseq, all probed here.
const PROTECTED: &str = "
      EXISTS(SELECT 1 FROM event_blob b WHERE b.event_id=e.event_id)
   OR EXISTS(SELECT 1 FROM artifact a WHERE a.source_event_id=e.event_id)
   OR EXISTS(SELECT 1 FROM message m WHERE m.source_event_id=e.event_id)
   OR EXISTS(SELECT 1 FROM message m WHERE m.session_id=e.stream_id AND m.finalized_seq=e.seq)
   OR EXISTS(SELECT 1 FROM checkpoint c WHERE c.through_gseq=e.gseq)
   OR EXISTS(SELECT 1 FROM checkpoint c WHERE c.file_change_cut=e.gseq)
   OR EXISTS(SELECT 1 FROM checkpoint c WHERE c.session_id=e.stream_id AND c.through_seq=e.seq)
   OR EXISTS(SELECT 1 FROM inbox i WHERE i.session_id=e.stream_id AND i.enqueued_seq=e.seq)
   OR EXISTS(SELECT 1 FROM ledger_note n WHERE n.source_event_id=e.event_id)
   OR EXISTS(SELECT 1 FROM ledger_note n WHERE n.session_id=e.stream_id AND n.evidence_seq=e.seq)
   OR EXISTS(SELECT 1 FROM chapter_card a WHERE a.source_event_id=e.event_id)
   OR EXISTS(SELECT 1 FROM chapter_card a WHERE a.session_id=e.stream_id AND a.start_seq=e.seq)
   OR EXISTS(SELECT 1 FROM chapter_card a WHERE a.session_id=e.stream_id AND a.end_seq=e.seq)
   OR EXISTS(SELECT 1 FROM file_workset w WHERE w.session_id=e.stream_id AND w.last_touched_seq=e.seq)
   OR EXISTS(SELECT 1 FROM file_change f WHERE f.prepared_gseq=e.gseq)
   OR EXISTS(SELECT 1 FROM file_change f WHERE f.completed_gseq=e.gseq)
   OR EXISTS(SELECT 1 FROM file_change f WHERE f.attributed_gseq=e.gseq)
   OR EXISTS(SELECT 1 FROM config_entry x WHERE x.source_event_id=e.event_id)
   OR EXISTS(SELECT 1 FROM projection_checkpoint p WHERE p.stream_id=e.stream_id AND p.through_seq=e.seq)
   OR EXISTS(SELECT 1 FROM command_dedupe d WHERE d.accepted_gseq=e.gseq)
   OR EXISTS(SELECT 1 FROM meta m WHERE m.key GLOB 'context_ack:*' AND CAST(m.value_json AS INTEGER)=e.gseq)
   OR EXISTS(SELECT 1 FROM stream s WHERE s.id=e.stream_id AND s.last_seq=e.seq)";

// The index is named: left to choose, SQLite walks every part ever streamed, in every session.
fn page_sql() -> String {
    format!("SELECT {EVENT_COLS},({PROTECTED}) FROM event e INDEXED BY event_run WHERE stream_id=?1 AND run_id=?2 AND gseq>?3 AND gseq<?4 AND type='message.part' ORDER BY gseq LIMIT {GROUP_ROWS}")
}

/// Fold a whole finished run in one transaction (offline copies). Live turns use `compact_pending`.
pub fn compact_run(tx: &Transaction<'_>, sid: &str, run: &str) -> Result<usize> {
    let (mut removed, mut after) = (0, Some(0));
    while let Some(from) = after {
        let (count, next) = compact_page(tx, sid, run, from)?;
        removed += count;
        after = next;
    }
    Ok(removed)
}

/// Fold up to one page of rows after `after`; returns where the next page starts, or `None` at the end.
/// A group the page cuts short is left to the next one, so pages end with the same rows as a single pass.
fn compact_page(tx: &Transaction<'_>, sid: &str, run: &str, mut after: u64) -> Result<(usize, Option<u64>)> {
    let terminal: Option<u64> = tx.query_row(
        "SELECT min(gseq) FROM event WHERE stream_id=?1 AND run_id=?2 AND type='run.finished'",
        (sid, run),
        |r| r.get(0),
    )?;
    let Some(terminal) = terminal else {
        return Ok((0, None));
    };
    let mut stmt = tx.prepare_cached(&page_sql())?;
    let mut rows = stmt.query((sid, run, after, terminal))?;
    let mut page = Vec::new();
    while let Some(r) = rows.next()? {
        page.push((read_event(r)?, r.get::<_, bool>(11)?));
    }
    drop(rows);
    let more = page.len() == GROUP_ROWS;
    let mut removed = 0;
    let mut group: Option<(Value, Vec<Boundary>)> = None;
    for ((event, meta), protected) in page {
        let gseq = number(&event, "gseq").ok_or_else(corrupt)?;
        after = gseq;
        // Existing groups are barriers, so re-running is a no-op even at size boundaries.
        let text = event["data"]["text"].as_str();
        if meta.is_some() || text.is_none() || event["data"].get(FROM).is_some() {
            removed += flush(tx, group.take())?;
            continue;
        }
        let len = text.unwrap_or_default().len();
        let mut boundary = Boundary {
            gseq,
            seq: number(&event, "seq").ok_or_else(corrupt)?,
            end: len,
            at_ms: event["at_ms"].as_i64().ok_or_else(corrupt)?,
            id: event["event_id"].as_str().ok_or_else(corrupt)?.to_owned(),
        };
        if let Some((previous, parts)) = group.as_mut() {
            let tail = parts.last().expect("nonempty group");
            if tail.gseq.checked_add(1) == Some(gseq)
                && parts.len() < GROUP_ROWS
                && fits_storage_wire_budget(previous, &event)?
                && coalesce_part(previous, &event)
            {
                boundary.end += tail.end;
                parts.push(boundary);
            } else {
                removed += flush(tx, group.take())?;
                group = Some((event, vec![boundary]));
            }
        } else {
            group = Some((event, vec![boundary]));
        }
        if protected {
            removed += flush(tx, group.take())?;
        }
    }
    match &group {
        // Only a full group can fill a page, so an open one always starts past the page's first row.
        Some((_, parts)) if more && parts.len() < GROUP_ROWS => after = parts[0].gseq - 1,
        _ => removed += flush(tx, group)?,
    }
    Ok((removed, more.then_some(after)))
}

fn flush(tx: &Transaction<'_>, group: Option<(Value, Vec<Boundary>)>) -> Result<usize> {
    let Some((event, parts)) = group else {
        return Ok(0);
    };
    if parts.len() < 2 {
        return Ok(0);
    }
    let last = parts.last().expect("nonempty group");
    tx.execute(
        "UPDATE event SET payload_json=?1,part_boundaries=?2,part_max_at_ms=?3 WHERE gseq=?4",
        (event["data"].to_string(), encode(&parts), parts.iter().map(|p| p.at_ms).max(), last.gseq),
    )?;
    let count = tx.execute("DELETE FROM event WHERE gseq>=?1 AND gseq<?2", (parts[0].gseq, last.gseq))?;
    if count != parts.len() - 1 {
        return Err(corrupt());
    }
    Ok(count)
}

/// A new FK may be created after compaction (e.g. create_checkpoint on an old
/// revision). Restore just its owning group before inserting that FK.
pub fn materialize_seq(tx: &Transaction<'_>, sid: &str, seq: u64) -> Result<()> {
    let gseq = gseq_at_seq(tx, sid, seq)?;
    if gseq == 0 {
        return Ok(());
    }
    let owner: Option<u64> = tx
        .query_row("SELECT gseq FROM event WHERE stream_id=?1 AND gseq>=?2 ORDER BY gseq LIMIT 1", (sid, gseq), |r| {
            r.get(0)
        })
        .optional()?;
    let Some(owner) = owner else {
        return Ok(());
    };
    if owner == gseq {
        return Ok(());
    }
    let (event, meta) = load_event(tx, owner)?;
    for event in slice_event(event, meta.as_deref(), EventBounds::default(), true)? {
        let e = record(event?)?;
        if e.gseq == owner {
            tx.execute(
                "UPDATE event SET payload_json=?1,part_boundaries=NULL,part_max_at_ms=NULL WHERE gseq=?2",
                (e.payload_json.to_string(), owner),
            )?;
        } else {
            tx.execute("INSERT INTO event(gseq,event_id,stream_id,seq,type,event_version,at_ms,operation_id,run_id,payload_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                rusqlite::params![e.gseq,e.event_id.as_str(),e.stream_id.as_str(),e.seq,e.event_type,e.event_version,e.at_ms,e.operation_id.as_ref().map(|x|x.as_str()),e.run_id.as_ref().map(|x|x.as_str()),e.payload_json.to_string()])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marking_a_part_looks_at_its_own_run_not_at_every_run_ever_started() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(crate::StoreConfig::new(dir.path())).unwrap();
        let plan: Vec<String> = store
            .read_with(|c| {
                let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {MARK_PENDING}"))?;
                let rows = q.query_map(("s", "r"), |r| r.get(3))?;
                Ok(rows.collect::<std::result::Result<_, _>>()?)
            })
            .unwrap();
        assert!(plan.iter().any(|step| step.contains("event_run (run_id=?")), "{plan:#?}");
    }

    #[test]
    fn folding_a_turn_reads_its_own_parts_not_every_part_ever_streamed() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(crate::StoreConfig::new(dir.path())).unwrap();
        let plan: Vec<String> = store
            .read_with(|c| {
                let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {}", page_sql()))?;
                let rows = q.query_map(("s", "r", 0, 9), |r| r.get(3))?;
                Ok(rows.collect::<std::result::Result<_, _>>()?)
            })
            .unwrap();
        assert!(plan[0].contains("event_run (run_id=?"), "{plan:#?}");
    }
}
