//! Literal transcript search. Never search the model prompt, raw event JSON, or
//! the skeletal/rationale FTS index: none of them is the user's transcript.
//!
//! `history.search`: top-level session_id, trimmed literal query (2–128 Unicode
//! scalars), optional limit (1–50), optional opaque cursor. Hits descend by
//! visible event seq. Follow next_cursor even on empty pages. through_seq is
//! the append fence; archived reflects the current message.is_squashed (also
//! set by explicit reverts), not whether the session is archived. Deliberately
//! hidden roles do not count toward this page's skipped_messages.
use crate::{attachments::plain_text, Error, Result};
use harness_store::{blobs, Store, StoreError};
use harness_types::{BlobRef, Block, HarnessFeatures, Message, Provenance, Role};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::sync::LazyLock;

mod evidence;
pub(super) use evidence::lookup as evidence;

const SCAN_ROWS: usize = 256;
const ITEM_BYTES: u64 = 1024 * 1024;
const PAGE_BYTES: u64 = 4 * ITEM_BYTES;

// Finalizing a queued user message moves its message row to the commit seq.
// Seek the original inputs separately, as the browser does, instead of looking
// up input.enqueued by unindexed JSON for every message. Bound BOTH seeks
// before filtering (a whole window may be tools). (stream_id,seq) is unique
// on event, so the union folds a still-pending input into one stable position.
const KEYS: &str = "
    WITH messages AS (
      SELECT finalized_seq AS seq FROM message INDEXED BY message_session_seq
      WHERE session_id=?1 AND finalized_seq<=?2
      ORDER BY finalized_seq DESC,id DESC LIMIT ?3
    ), inputs AS (
      SELECT seq FROM event INDEXED BY event_stream_type_seq
      WHERE stream_id=?1 AND type='input.enqueued' AND seq<=?2
      ORDER BY seq DESC LIMIT ?3
    )
    SELECT seq FROM messages UNION SELECT seq FROM inputs ORDER BY seq DESC LIMIT ?3";

// Process-local authenticated cursor. Never put the query, ids or message text
// into a cursor; a restart invalidates it rather than resuming on another log.
fn cursor(sid: &str, query: &str, through: u64, next: u64) -> String {
    static KEY: LazyLock<[u8; 32]> = LazyLock::new(|| {
        let mut key = [0; 32];
        getrandom::getrandom(&mut key).expect("OS entropy unavailable");
        key
    });
    let input = serde_json::to_vec(&(sid, query, through, next)).expect("scalar tuple");
    let tag = blake3::keyed_hash(&KEY, &input);
    format!("1:{through}:{next}:{tag}")
}

fn parse_cursor(sid: &str, query: &str, token: &str) -> Result<(u64, u64)> {
    let mut fields = token.split(':').skip(1);
    let mut number = || {
        fields
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(Error::invalid)
    };
    let (through, next) = (number()?, number()?);
    if next == 0 || next > through || token != cursor(sid, query, through, next) {
        return Err(Error::invalid());
    }
    Ok((through, next))
}

// One hit per message. String.slice uses UTF-16 code units, not UTF-8 bytes
// or Unicode scalar indices. Keep the entire match even at the query limit.
fn snippet(text: &str, query: &str) -> Option<(String, usize, usize)> {
    let pos = text.find(query)?;
    let end = pos + query.len();
    let left = text[..pos]
        .char_indices()
        .rev()
        .nth(47)
        .map_or(0, |(i, _)| i);
    let right = text[end..]
        .char_indices()
        .nth(72)
        .map_or(text.len(), |(i, _)| end + i);
    let start = text[left..pos].encode_utf16().count();
    Some((
        text[left..right].to_owned(),
        start,
        start + query.encode_utf16().count(),
    ))
}

// The user row may already have been replaced by a model-facing finalization.
// Require an immutable display link owned by the original input event. Only
// pre-attachment, single-body plain text is safe without this link.
fn display_ref(
    data: &Value,
    input: bool,
    direct_hash: Option<&str>,
    linked: bool,
) -> Option<BlobRef> {
    let reference = if input && data.get("display_content_ref").is_some() {
        if !linked {
            return None;
        }
        &data["display_content_ref"]
    } else {
        let body = &data["content_ref"];
        if direct_hash.is_none() || body["blake3"].as_str() != direct_hash {
            return None;
        }
        if input
            && (data.get("model_content_ref").is_some()
                || data.get("attachments").is_some()
                || body["media_type"] != "text/plain")
        {
            return None;
        }
        body
    };
    serde_json::from_value(reference.clone()).ok()
}

// Accept only known display formats. A missing/malformed display reference
// must not quietly fall back to the model body or serialized structured data.
fn display_body(data: &Value, input: bool, seq: u64, media: &str, bytes: &[u8]) -> Option<String> {
    if media == "text/plain" {
        let text = std::str::from_utf8(bytes).ok()?;
        // Legacy assistant fallback finalizations write the cleaned text twice.
        if !input && data["text"].as_str() != Some(text) {
            return None;
        }
        // The normal projection decodes structured payloads before UTF-8.
        if serde_json::from_slice::<Message>(bytes).is_ok()
            || serde_json::from_slice::<Vec<Block>>(bytes).is_ok()
        {
            return None;
        }
        return Some(text.to_owned());
    }
    if media != "application/json" {
        return None;
    }
    if input {
        let blocks = serde_json::from_slice::<Vec<Block>>(bytes).ok()?;
        return blocks
            .iter()
            .all(|b| matches!(b, Block::Text { .. } | Block::Image { .. }))
            .then(|| plain_text(&blocks));
    }
    let message = serde_json::from_slice::<Message>(bytes).ok()?;
    if message.role != Role::Assistant
        || message.seq != seq
        || data["message_id"] != message.id.as_str()
        || !matches!(message.source, Provenance::Model { .. })
        || message
            .native_items
            .iter()
            .any(|i| i.kind == "job_notification")
    {
        return None;
    }
    let text = plain_text(&message.blocks);
    // Evidence validation changes note diagnostics, not the cleaned body. Do
    // not load the full set of session seqs just to remove private notes.
    Some(if message.extracted_notes.is_empty() {
        text
    } else {
        harness_context::extract_notes(&text, &HarnessFeatures::ultra_saver()).cleaned_text
    })
}

struct Source<'a> {
    session: &'a str,
    event_id: &'a str,
    seq: u64,
    input: bool,
    data: &'a Value,
}

enum Projection<'a> {
    Visible {
        id: &'a str,
        role: &'static str,
        archived: bool,
        text: String,
    },
    Hidden,
    Missing,
    Evicted,
    Unsupported,
}

// A single projection policy for search hits and explicitly cited sources.
// Nothing here falls back to the model body, even on eviction or corruption.
impl<'a> Source<'a> {
    fn project(
        &self,
        tx: &Connection,
        store: &Store,
        remaining: &mut u64,
    ) -> std::result::Result<Projection<'a>, StoreError> {
        use Projection::*;
        let Source {
            session,
            event_id,
            seq,
            input,
            data,
        } = *self;
        let role = if input { "user" } else { "assistant" };
        if data.get("notification").is_some()
            || data["role"] == "system_notification"
            || (!input && matches!(data["role"].as_str(), Some("user" | "tool" | "system")))
        {
            return Ok(Hidden);
        }
        let Some(id) = data["message_id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256)
        else {
            return Ok(Unsupported);
        };
        let has_user_id = data["input_id"].as_str().is_some_and(|id| !id.is_empty());
        if (input && !has_user_id)
            || ((!input || data.get("role").is_some()) && data["role"] != role)
        {
            return Ok(Unsupported);
        }
        let mut identity = tx.prepare_cached(
            "SELECT is_squashed, CASE WHEN source_event_id=?4 AND finalized_seq=?5 THEN body_hash END,
             EXISTS(SELECT 1 FROM event_blob WHERE event_id=?4 AND blob_hash=?6 AND purpose='input_display_content')
             FROM message WHERE session_id=?1 AND id=?2 AND role=?3")?;
        let record = identity
            .query_row(
                (
                    session,
                    id,
                    role,
                    event_id,
                    seq,
                    data["display_content_ref"]["blake3"].as_str(),
                ),
                |r| Ok((r.get(0)?, r.get::<_, Option<String>>(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((archived, direct_hash, linked)) = record else {
            return Ok(Missing);
        };
        let text = if input && data.get("display_text").is_some() {
            data["display_text"].as_str().map(str::to_owned)
        } else {
            let Some(body) = display_ref(data, input, direct_hash.as_deref(), linked) else {
                return Ok(Unsupported);
            };
            *remaining -= body.bytes.min(ITEM_BYTES);
            if body.bytes > ITEM_BYTES {
                return Ok(Unsupported);
            }
            let Some(bytes) =
                blobs::read_verified_blob_with_conn(tx, store.root_dir(), &body, ITEM_BYTES)?
            else {
                return Ok(match blobs::get_blob_meta_with_conn(tx, &body.blake3)? {
                    Some(meta) if meta.storage == harness_store::BlobStorageKind::Evicted => {
                        Evicted
                    }
                    None => Missing,
                    _ => Unsupported,
                });
            };
            display_body(data, input, seq, &body.media_type, &bytes)
        };
        Ok(match text {
            Some(text) => Visible {
                id,
                role,
                archived,
                text,
            },
            None => Unsupported,
        })
    }
}

pub(super) fn search(store: &Store, params: Value) -> Result<Value> {
    let sid = params["session_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && *s != "global" && s.len() <= 256)
        .ok_or_else(Error::invalid)?;
    let query = params["query"]
        .as_str()
        .map(str::trim)
        .filter(|q| q.len() <= 512 && (2..=128).contains(&q.chars().count()))
        .ok_or_else(Error::invalid)?;
    let limit = params
        .get("limit")
        .map(|v| {
            v.as_u64()
                .filter(|n| (1..=50).contains(n))
                .ok_or_else(Error::invalid)
        })
        .transpose()?
        .unwrap_or(20) as usize;
    let page = params
        .get("cursor")
        .map(|v| {
            let token = v
                .as_str()
                .filter(|s| s.len() <= 128)
                .ok_or_else(Error::invalid)?;
            parse_cursor(sid, query, token)
        })
        .transpose()?;

    Ok(store.read_with(|conn| {
        let tx = conn.unchecked_transaction()?;
        let head = tx.query_row("SELECT (SELECT st.last_seq FROM session s JOIN stream st ON st.id=s.id
            WHERE s.id=?1 AND s.state<>'deleted' AND s.parent_session_id IS NULL)",
            [sid], |r| r.get::<_, Option<u64>>(0))?
            .ok_or_else(|| StoreError::NotFound {entity: "session", id: sid.into()})?;
        let (through, upper) = page.unwrap_or((head, head));
        if through > head {
            return Err(StoreError::InvalidArgument("stale cursor".into()));
        }
        let mut keys = tx.prepare_cached(KEYS)?;
        let mut rows = keys.query((sid, upper, SCAN_ROWS as u64 + 1))?;
        let mut event = tx.prepare_cached(
            "SELECT type, event_id, at_ms,
               CASE WHEN event_version=1 AND octet_length(payload_json)<=?3 THEN payload_json END
             FROM event WHERE stream_id=?1 AND seq=?2")?;
        let mut hits = Vec::new();
        let mut skipped = 0;
        let mut remaining = PAGE_BYTES;
        let mut next_cursor = None;
        let mut scanned = 0;
        while let Some(row) = rows.next()? {
            let seq: u64 = row.get(0)?;
            // Reserve a worst-case event plus one blob before advancing. An
            // empty page can still have a cursor to an older matching window.
            if scanned == SCAN_ROWS || hits.len() == limit || remaining < 2 * ITEM_BYTES {
                next_cursor = Some(cursor(sid, query, through, seq));
                break;
            }
            scanned += 1;
            let mut source = event.query((sid, seq, ITEM_BYTES))?;
            let Some(e) = source.next()? else { skipped += 1; continue };
            let input = match e.get::<_, String>(0)?.as_str() {
                "input.enqueued" => true,
                "message.finalized" => false,
                _ => { skipped += 1; continue; }
            };
            let Some(raw) = e.get::<_, Option<String>>(3)? else { skipped += 1; continue };
            remaining -= raw.len() as u64;
            let Ok(data) = serde_json::from_str::<Value>(&raw) else { skipped += 1; continue };
            let event_id: String = e.get(1)?;
            let source = Source { session: sid, event_id: &event_id, seq, input, data: &data };
            let (id, role, archived, text) = match source.project(&tx, store, &mut remaining)? {
                Projection::Visible { id, role, archived, text } => (id, role, archived, text),
                Projection::Hidden => continue,
                _ => { skipped += 1; continue; }
            };
            if let Some((snippet, start, end)) = snippet(&text, query) {
                hits.push(json!({
                    "message_id":id, "seq":seq.to_string(), "role":role,
                    "at_ms":e.get::<_, i64>(2)?, "archived":archived,
                    "snippet":snippet, "match_start":start, "match_end":end,
                }));
            }
        }
        Ok(json!({"hits":hits,"next_cursor":next_cursor,"through_seq":through.to_string(),"skipped_messages":skipped}))
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_search_plan_bounds_both_index_seeks_before_filtering() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(harness_store::StoreConfig::new(dir.path())).unwrap();
        let plan = store
            .read_with(|c| {
                let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {KEYS}"))?;
                let rows = stmt.query_map(("test", 1000, SCAN_ROWS as u32 + 1), |row| {
                    row.get::<_, String>(3)
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?.join("\n"))
            })
            .unwrap();
        assert!(
            plan.contains("SEARCH message USING COVERING INDEX message_session_seq")
                && plan.contains("finalized_seq<?"),
            "{plan}"
        );
        assert!(
            plan.contains("SEARCH event USING COVERING INDEX event_stream_type_seq")
                && plan.contains("seq<?"),
            "{plan}"
        );
        assert!(
            !plan.contains("SCAN message ") && !plan.contains("SCAN event "),
            "{plan}"
        );
    }

    #[test]
    fn history_search_never_snippets_native_or_tool_fields() {
        let data = json!({"message_id":"m"});
        let mut message = json!({
            "id":"m","seq":5,"role":"assistant",
            "blocks":[{"type":"reasoning","text":"隐藏思考"},{"type":"text","text":"公开正文"},
              {"type":"tool_use","call_id":"call","name":"test","input":{"anything":"隐藏参数"},"rationale":"隐藏理由"},
              {"type":"tool_result","call_id":"call","content":"隐藏工具结果","is_error":false},
              {"type":"harness_note","source":"test","text":"隐藏注入"}],
            "source":{"kind":"model","provider_id":"fixture","model_id":"demo","tier":"med"},
            "extracted_notes":[],"is_pinned":false,"complete":true,"skeletal_summary":"隐藏摘要",
            "native_items":[{"backend":"fixture","kind":"usage","payload":{"value":"隐藏原始记录"}}]
        });
        let display = |value: &Value| {
            display_body(
                &data,
                false,
                5,
                "application/json",
                &serde_json::to_vec(value).unwrap(),
            )
        };
        assert_eq!(display(&message).as_deref(), Some("公开正文"));
        message["native_items"][0]["kind"] = json!("job_notification");
        assert_eq!(display(&message), None);
        message["native_items"] = json!([]);
        message["source"] = json!({"kind":"core_synthetic"});
        assert_eq!(display(&message), None);
    }
}
