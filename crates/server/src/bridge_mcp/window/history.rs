//! The history tool: read one record of the session, or search in the last ones.

use super::*;

pub(super) const HISTORY_SCAN_LIMIT: usize = 1000;
/// Rows of one read while a search goes back in time: enough for most searches, and little to hold in memory.
const HISTORY_CHUNK: usize = 50;
pub(super) const HISTORY_MATCH_LIMIT: usize = 20;
pub(super) const HISTORY_QUERY_BYTES: usize = 200;
/// Holds a long request of the user in one page. With 4 KB, models needed several calls for it.
pub(super) const HISTORY_PAGE_BYTES: usize = 16 * 1024;
// Exact reads, search and nearby IDs must agree on both session and readable event kinds.
pub(super) const HISTORY_ROWS: &str = "FROM event e LEFT JOIN message m
    ON m.source_event_id=e.event_id AND m.session_id=e.stream_id
    WHERE e.stream_id=?1 AND (e.type IN (?2,'note.recorded','context.bridge_ledger') OR m.id IS NOT NULL)
      AND e.seq BETWEEN ?3 AND ?4";

/// What a call asks for.
enum Request {
    Read { seq: u64, page: Option<(usize, usize)> },
    Search { query: String, newest: u64 },
}

impl Request {
    fn parse(input: &Value) -> Result<Self, String> {
        let action = required(input, "action", 10)?;
        // Raw MCP calls can bypass the catalog's additionalProperties check. A misspelled
        // page option must not accidentally turn into an unbounded read.
        let (fields, other): (&[&str], &[&str]) = match action {
            "read" => (&["action", "seq", "offset_bytes", "max_bytes"], &["query", "before_seq"]),
            "search" => (&["action", "query", "before_seq"], &["seq", "offset_bytes", "max_bytes"]),
            _ => return Err("Expected action read or search".into()),
        };
        // Strict-schema models (e.g. GPT on Responses) fill every declared property, so the
        // other action's fields arrive as "" / 0 / a stray number. Those are schema-known and
        // irrelevant here: drop them. Only undeclared keys (typos) are rejected.
        let mut cleaned = input.as_object().cloned().unwrap_or_default();
        cleaned.retain(|k, _| !other.contains(&k.as_str()));
        if let Some(bad) = cleaned.keys().find(|k| !fields.contains(&k.as_str())) {
            return Err(format!("Unknown history field `{bad}`. Use read with seq and optional offset_bytes/max_bytes, or search with query and optional before_seq."));
        }
        let input = Value::Object(cleaned);
        if action == "read" {
            Self::read(&input)
        } else {
            Self::search(&input)
        }
    }

    fn read(input: &Value) -> Result<Self, String> {
        let seq = input["seq"]
            .as_u64()
            .filter(|v| *v > 0 && *v <= i64::MAX as u64)
            .ok_or("A positive history seq is required")?;
        if input.get("max_bytes").is_none() && input.get("offset_bytes").is_none() {
            return Ok(Self::Read { seq, page: None });
        }
        let offset = input
            .get("offset_bytes")
            .map_or(Some(0), Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or("offset_bytes must be a nonnegative integer")?;
        let max = input
            .get("max_bytes")
            .map_or(Some(HISTORY_PAGE_BYTES as u64), Value::as_u64)
            .filter(|n| (4..=HISTORY_PAGE_BYTES as u64).contains(n))
            .ok_or_else(|| format!("max_bytes must be between 4 and {HISTORY_PAGE_BYTES}"))?;
        Ok(Self::Read { seq, page: Some((offset, max as usize)) })
    }

    fn search(input: &Value) -> Result<Self, String> {
        let query = required(input, "query", HISTORY_QUERY_BYTES).map_err(|_| {
            format!("Search needs a nonempty literal substring of at most {HISTORY_QUERY_BYTES} UTF-8 bytes.")
        })?;
        let newest = match input.get("before_seq") {
            None => i64::MAX as u64,
            Some(v) => {
                v.as_u64()
                    .filter(|n| *n > 0 && *n <= i64::MAX as u64)
                    .ok_or("before_seq must be a positive history number and is only valid for search")?
                    - 1
            }
        };
        Ok(Self::Search { query: query.to_lowercase(), newest })
    }
}

struct Row {
    seq: u64,
    kind: String,
    payload: String,
    /// Blob with the text of a message.
    body: Option<String>,
}

/// The readable records of one session. They have no part in the state of the window, so a long search holds up no other tool.
pub(super) struct History {
    pub(super) store: Store,
    pub(super) session: String,
}

impl History {
    pub(super) fn answer(&self, input: &Value) -> Result<Value, String> {
        match Request::parse(input)? {
            Request::Read { seq, page } => self.read(seq, page),
            Request::Search { query, newest } => self.search(&query, newest),
        }
    }

    /// The newest records of a range first.
    fn rows(&self, oldest: u64, newest: u64, limit: usize) -> Result<Vec<Row>, String> {
        self.store
            .read_with(|c| {
                let mut q = c.prepare_cached(&format!(
                    "SELECT e.seq,e.type,e.payload_json,m.body_hash {HISTORY_ROWS} ORDER BY e.seq DESC LIMIT ?5"
                ))?;
                let rows = q.query_map((&self.session, ACTION, oldest, newest, limit), |r| {
                    Ok(Row { seq: r.get(0)?, kind: r.get(1)?, payload: r.get(2)?, body: r.get(3)? })
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .map_err(|e| e.to_string())
    }

    fn text(&self, payload: String, body: Option<&str>) -> Result<String, String> {
        let Some(hash) = body else { return Ok(payload) };
        let blob = self.store.get_blob(hash).map_err(|e| e.to_string())?;
        Ok(blob.and_then(|b| String::from_utf8(b).ok()).unwrap_or(payload))
    }

    fn read(&self, seq: u64, page: Option<(usize, usize)>) -> Result<Value, String> {
        let Some(row) = self.rows(seq, seq, 1)?.pop() else { return Err(self.missing(seq)?) };
        let original = self.text(row.payload, row.body.as_deref())?;
        let record = if let Some((offset, max)) = page {
            if !original.is_char_boundary(offset) {
                return Err(format!("offset_bytes must be a UTF-8 boundary in 0..={}; use a returned offset_bytes or next_offset_bytes.", original.len()));
            }
            // Page the exact source searched, not the pretty-printed JSON of a full read.
            let end = original.floor_char_boundary(offset.saturating_add(max));
            json!({"seq":seq,"kind":row.kind,"excerpt":&original[offset..end],
                "offset_bytes":offset,"total_bytes":original.len(),
                "next_offset_bytes":(end < original.len()).then_some(end)})
        } else {
            json!({"seq":seq,"kind":row.kind,"original":serde_json::from_str::<Value>(&original).unwrap_or(Value::String(original))})
        };
        Ok(json!({"records":[record],"search_truncated":false}))
    }

    /// Goes back from the newest record until there are enough matches; reads no further than that.
    fn search(&self, query: &str, mut newest: u64) -> Result<Value, String> {
        let mut found = Vec::new();
        let mut scanned = 0;
        'back: while scanned < HISTORY_SCAN_LIMIT {
            let rows = self.rows(1, newest, HISTORY_CHUNK.min(HISTORY_SCAN_LIMIT - scanned))?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                scanned += 1;
                newest = row.seq - 1;
                let original = self.text(row.payload, row.body.as_deref())?;
                if let Some((offset, snippet)) = snippet_around(&original, query) {
                    found.push(json!({"seq":row.seq,"kind":row.kind,"snippet":snippet,
                        "offset_bytes":offset,"total_bytes":original.len()}));
                }
                if found.len() == HISTORY_MATCH_LIMIT {
                    break 'back;
                }
            }
        }
        // An older record makes the search incomplete, not the limit that was reached.
        let truncated = scanned > 0 && !self.rows(1, newest, 1)?.is_empty();
        let empty = found.is_empty();
        let mut result = json!({"records":found,"search_truncated":truncated});
        if truncated {
            result["next_before_seq"] = json!(newest + 1);
        } else if empty {
            result["hint"] = json!(
                "No literal match on this page. Try a shorter distinctive substring, not a regex or list of terms."
            );
        }
        Ok(result)
    }

    /// What to say about a number that names no readable record.
    fn missing(&self, seq: u64) -> Result<String, String> {
        // Seek one readable number on each side; never expose unrelated events or neighboring bodies.
        let radius = HISTORY_SCAN_LIMIT as u64;
        let nearby = self
            .store
            .read_with(|db| {
                let mut ids = Vec::new();
                for (low, high, order) in [
                    (seq.saturating_sub(radius), seq - 1, "DESC"),
                    (seq + 1, (seq + radius).min(i64::MAX as u64), "ASC"),
                ] {
                    if low > high {
                        continue;
                    }
                    let mut q =
                        db.prepare(&format!("SELECT e.seq,e.type {HISTORY_ROWS} ORDER BY e.seq {order} LIMIT 1"))?;
                    let mut rows = q.query((&self.session, ACTION, low, high))?;
                    if let Some(row) = rows.next()? {
                        ids.push(format!("[#{}] {}", row.get::<_, u64>(0)?, row.get::<_, String>(1)?));
                    }
                }
                Ok(ids)
            })
            .map_err(|e| e.to_string())?;
        let hint = if nearby.is_empty() {
            "Try search with a short literal substring.".to_owned()
        } else {
            format!(
                "Nearby readable entries: {}. Use their seq; history numbers are not consecutive.",
                nearby.join(", ")
            )
        };
        Ok(format!("History number not found in this session. {hint}"))
    }
}

/// The text around the first match, and the byte where it begins. The query is in lower case.
fn snippet_around(original: &str, query: &str) -> Option<(usize, String)> {
    let folded = original.to_lowercase();
    let pos = folded.find(query)?;
    // Lowercasing can expand a scalar (İ → i + dot) or shrink bytes (K → k).
    // Map the snippet back to an original byte boundary without allocating an index.
    let context = 70.min(220usize.saturating_sub(query.chars().count()));
    let skip = folded[..pos].chars().count().saturating_sub(context);
    let offset = if original.is_ascii() {
        skip
    } else {
        original.char_indices().flat_map(|(i, ch)| ch.to_lowercase().map(move |_| i)).nth(skip).unwrap_or(0)
    };
    Some((offset, original[offset..].chars().take(220).collect()))
}

impl WindowTurn {
    pub(super) fn history(&self) -> History {
        History { store: self.store.clone(), session: self.session.clone() }
    }
}
