//! Resolve one persisted ledger citation, never a free-form history address.
//! Read the note, its immutable provenance, and its source in one snapshot.
//! No path/anchor reads, actor calls, model, tool execution or transcript replay.
use super::{Projection, Source, ITEM_BYTES};
use crate::{agy_mcp::window::ledger_evidence, Error};
use harness_store::{Store, StoreError};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

const EXCERPT_CHARS: usize = 1200;
const NOTE_BYTES: u64 = 64 * 1024;

enum Citation {
    Ordinary,
    Bridge,
    Unverified,
}

fn citation(tx: &Connection, sid: &str, id: &str, seq: u64) -> Result<Citation, StoreError> {
    let (first, recorded, raw, content) = tx.query_row(
        "SELECT n.evidence_seq, e.seq,
             CASE WHEN e.event_version=1 AND octet_length(e.payload_json)<=?3 THEN e.payload_json END,
             CASE WHEN octet_length(n.content)<=?3 THEN n.content END
         FROM ledger_note n JOIN session s ON s.id=n.session_id
         JOIN event e ON e.event_id=n.source_event_id AND e.stream_id=s.id AND e.type='note.recorded'
         WHERE n.id=?2 AND s.id=?1 AND s.state<>'deleted' AND s.parent_session_id IS NULL",
        (sid, id, NOTE_BYTES),
        |r| Ok((
            r.get::<_, Option<u64>>(0)?,
            r.get::<_, u64>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
        )),
    ).optional()?.ok_or_else(|| StoreError::NotFound {
        entity: "ledger note",
        id: id.to_owned(),
    })?;
    let Some(note) = raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Ok(Citation::Unverified);
    };
    let (Some(first), Some(content)) = (first, content) else {
        return Ok(Citation::Unverified);
    };
    if seq >= recorded
        || first >= recorded
        || first == 0
        || note["note_id"] != id
        || note["session_id"] != sid
        || note["evidence_seq"] != first
        || !note["evidence_status"].is_null()
        || note["content"] != content
    {
        return Ok(Citation::Unverified);
    }

    // Only bridge writers persist additional evidence inside the structured
    // note. Arbitrary JSON in an inline note cannot grant extra references.
    if id.starts_with("bridge-ledger-") {
        if note["source"] == "user_rpc"
            && ledger_evidence(&content)
                .is_some_and(|refs| refs.first() == Some(&first) && refs.contains(&seq))
        {
            return Ok(Citation::Bridge);
        }
    } else if first == seq && matches!(note["source"].as_str(), Some("inline_note" | "user_rpc")) {
        return Ok(Citation::Ordinary);
    }
    Ok(Citation::Unverified)
}

// The indexed, bounded reverse lookup is needed only for a citation to a
// finalized user message. Its canonical blob is not the display transcript.
// At most 64 input headers of 64 KiB; never scan a whole session by JSON.
fn original_input(
    tx: &Connection,
    sid: &str,
    before: u64,
    id: &str,
) -> Result<Option<(u64, String, Value)>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT seq, event_id, CASE WHEN event_version=1 AND octet_length(payload_json)<=65536 THEN payload_json END
         FROM event INDEXED BY event_stream_type_seq WHERE stream_id=?1 AND type='input.enqueued' AND seq<?2
         ORDER BY seq DESC LIMIT 64")?;
    let mut rows = stmt.query((sid, before))?;
    while let Some(row) = rows.next()? {
        let Some(raw) = row.get::<_, Option<String>>(2)? else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if data["message_id"] == id {
            return Ok(Some((row.get(0)?, row.get(1)?, data)));
        }
    }
    Ok(None)
}

// Only a unanimous, bounded projection of same-run assistant messages is
// evidence of a folded run. This does NOT imply any external write was undone.
fn run_archived(tx: &Connection, sid: &str, run: Option<&str>) -> Result<Option<bool>, StoreError> {
    let Some(run) = run.filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    Ok(tx.query_row(
        "WITH bounded AS MATERIALIZED (
            SELECT event_id,stream_id FROM event INDEXED BY event_run WHERE run_id=?2 LIMIT 257
         )
         SELECT CASE WHEN (SELECT count(*) FROM bounded)<=256 AND min(m.is_squashed)=max(m.is_squashed)
                THEN min(m.is_squashed) END
         FROM bounded b CROSS JOIN message m ON m.source_event_id=b.event_id
         WHERE b.stream_id=?1 AND m.session_id=?1 AND m.role='assistant'",
        (sid,run), |r| r.get(0))?)
}

// Never even fetch raw tool inputs, results, file refs, display or rationale
// from SQLite. json_type keeps genuine booleans distinct from numeric 0/1.
const SOURCE: &str = "
    SELECT type, event_id, at_ms, run_id,
      CASE WHEN event_version=1 AND octet_length(payload_json)<=?3 THEN
        CASE WHEN type IN ('input.enqueued','message.finalized') THEN payload_json
             WHEN type IN ('context.bridge_action','tool.state') THEN
             json_object('name',json_extract(payload_json,'$.name'),
                         'state',json_extract(payload_json,'$.state'),
                         'is_error',json_type(payload_json,'$.is_error'),
                         'mutated',json_type(payload_json,'$.mutated')) END
      END FROM event WHERE stream_id=?1 AND seq=?2";

pub(in crate::rpc) fn lookup(store: &Store, params: Value) -> crate::Result<Value> {
    let key = |name: &str| {
        params[name]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 256)
            .ok_or_else(Error::invalid)
    };
    let sid = key("session_id")?;
    let note = key("note_id")?;
    let requested = key("seq")?;
    let seq = crate::replay::decimal(requested)?;
    if sid == "global" || seq == 0 || seq > i64::MAX as u64 {
        return Err(Error::invalid());
    }
    Ok(store.read_with(|conn| {
        let tx = conn.unchecked_transaction()?;
        resolve(&tx, store, sid, note, seq)
    })?)
}

fn resolve(
    tx: &Connection,
    store: &Store,
    sid: &str,
    note: &str,
    seq: u64,
) -> Result<Value, StoreError> {
    let requested = seq.to_string();
    let unavailable = |status: &str| json!({"seq":requested,"status":status});
    let citation = citation(tx, sid, note, seq)?;
    if matches!(citation, Citation::Unverified) {
        return Ok(unavailable("unverified"));
    }
    let source = tx
        .query_row(SOURCE, (sid, seq, ITEM_BYTES), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })
        .optional()?;
    let Some((kind, mut event_id, at, run, raw)) = source else {
        return Ok(unavailable("missing"));
    };
    let Some(mut data) = raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Ok(unavailable("unsupported"));
    };

    if matches!(citation, Citation::Bridge)
        && (kind != "context.bridge_action" || data["is_error"] != "false")
    {
        return Ok(unavailable("unverified"));
    }
    if matches!(kind.as_str(), "context.bridge_action" | "tool.state") {
        let Some(name) = data["name"].as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
        }) else {
            return Ok(unavailable("unsupported"));
        };
        let state = match kind.as_str() {
            "context.bridge_action" if data["is_error"] == "false" => "completed",
            "context.bridge_action" if data["is_error"] == "true" => "failed",
            "tool.state" => match data["state"].as_str() {
                Some(state @ ("completed" | "failed" | "cancelled")) => state,
                _ => return Ok(unavailable("unsupported")),
            },
            _ => return Ok(unavailable("unsupported")),
        };
        let archived = run_archived(tx, sid, run.as_deref())?;
        return Ok(
            json!({"seq":requested, "status":"available", "kind":"tool", "source_type":kind,
                "tool_name":name, "state":state, "at_ms":at, "archived":archived,
                "mutated":match data["mutated"].as_str() { Some("true")=>Some(true), Some("false")=>Some(false), _=>None }}),
        );
    }

    let mut display_seq = seq;
    if kind == "message.finalized" && data["role"] == "user" {
        let Some(id) = data["message_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            return Ok(unavailable("unsupported"));
        };
        // Reject synthetic notifications, mismatched finalizations and stale
        // aliases before following the id back to a distinct display event.
        if data.get("notification").is_some()
            || !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1 AND id=?2
                 AND source_event_id=?3 AND finalized_seq=?4 AND role='user')",
                (sid, id, &event_id, seq),
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(unavailable("unsupported"));
        }
        let Some(original) = original_input(tx, sid, seq, id)? else {
            return Ok(unavailable("unsupported"));
        };
        (display_seq, event_id, data) = original;
    }
    let source = Source {
        session: sid,
        event_id: &event_id,
        seq: display_seq,
        input: kind == "input.enqueued" || display_seq != seq,
        data: &data,
    };
    let mut budget = ITEM_BYTES;
    Ok(match source.project(tx, store, &mut budget)? {
        Projection::Visible {
            id,
            role,
            archived,
            text,
        } if !text.trim().is_empty() => {
            let end = text
                .char_indices()
                .nth(EXCERPT_CHARS)
                .map_or(text.len(), |(i, _)| i);
            json!({"seq":requested, "status":"available", "kind":role, "source_type":kind,
                    "message_id":id,"display_seq":display_seq.to_string(),"at_ms":at, "archived":archived,
                    "text":&text[..end],"truncated":end<text.len()})
        }
        Projection::Evicted => unavailable("evicted"),
        Projection::Missing => unavailable("missing"),
        _ => unavailable("unsupported"),
    })
}
