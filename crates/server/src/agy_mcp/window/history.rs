//! The history tool: read one record of the session, or search in the last ones.

use super::*;

pub(super) const HISTORY_SCAN_LIMIT: usize = 1000;
pub(super) const HISTORY_MATCH_LIMIT: usize = 20;
pub(super) const HISTORY_QUERY_BYTES: usize = 200;
pub(super) const HISTORY_PAGE_BYTES: usize = 4096;
// Exact reads, search and nearby IDs must agree on both session and readable event kinds.
pub(super) const HISTORY_ROWS: &str = "FROM event e LEFT JOIN message m
    ON m.source_event_id=e.event_id AND m.session_id=e.stream_id
    WHERE e.stream_id=?1 AND (e.type IN (?2,'note.recorded','context.bridge_ledger') OR m.id IS NOT NULL)
      AND e.seq BETWEEN ?3 AND ?4";

impl WindowTurn {
    pub(super) fn history(&self, input: &Value) -> Result<Value, String> {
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
        let input = &Value::Object(cleaned);
        let seq = if action == "read" {
            Some(
                input["seq"]
                    .as_u64()
                    .filter(|v| *v > 0 && *v <= i64::MAX as u64)
                    .ok_or("A positive history seq is required")?,
            )
        } else {
            None
        };
        let query = if action == "search" {
            Some(
                required(input, "query", HISTORY_QUERY_BYTES)
                    .map_err(|_| {
                        format!(
                            "Search needs a nonempty literal substring of at most {HISTORY_QUERY_BYTES} UTF-8 bytes."
                        )
                    })?
                    .to_lowercase(),
            )
        } else {
            None
        };
        let before = match input.get("before_seq") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .filter(|n| *n > 0 && *n <= i64::MAX as u64)
                    .ok_or("before_seq must be a positive history number and is only valid for search")?,
            ),
        };
        let page = if input.get("max_bytes").is_some() || input.get("offset_bytes").is_some() {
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
            Some((offset, max as usize))
        } else {
            None
        };
        let rows = self
            .store
            .read_with(|c| {
                let mut q = c.prepare(&format!(
                    "SELECT e.seq,e.type,e.payload_json,m.body_hash {HISTORY_ROWS} ORDER BY e.seq DESC LIMIT ?5"
                ))?;
                let lower = seq.unwrap_or(1);
                let upper = seq.unwrap_or_else(|| before.map_or(i64::MAX as u64, |n| n - 1));
                let limit = if query.is_some() { HISTORY_SCAN_LIMIT + 1 } else { 1 };
                let rows = q.query_map((&self.session, ACTION, lower, upper, limit), |r| {
                    Ok((
                        r.get::<_, u64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .map_err(|e| e.to_string())?;
        let mut found = Vec::new();
        let candidates = rows.len();
        let mut scanned = 0;
        let mut last_seq = None;
        for (seq, kind, raw, hash) in rows.into_iter().take(HISTORY_SCAN_LIMIT) {
            scanned += 1;
            last_seq = Some(seq);
            let original = match hash {
                Some(hash) => self
                    .store
                    .get_blob(&hash)
                    .map_err(|e| e.to_string())?
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or(raw),
                None => raw,
            };
            if let Some(query) = &query {
                let folded = original.to_lowercase();
                let Some(pos) = folded.find(query) else {
                    continue;
                };
                // Lowercasing can expand a scalar (İ → i + dot) or shrink bytes (K → k).
                // Map the snippet back to an original byte boundary without allocating an index.
                let context = 70.min(220usize.saturating_sub(query.chars().count()));
                let skip = folded[..pos].chars().count().saturating_sub(context);
                let offset = if original.is_ascii() {
                    skip
                } else {
                    original.char_indices().flat_map(|(i, ch)| ch.to_lowercase().map(move |_| i)).nth(skip).unwrap_or(0)
                };
                let snippet = original[offset..].chars().take(220).collect::<String>();
                found.push(json!({"seq":seq,"kind":kind,"snippet":snippet,
                    "offset_bytes":offset,"total_bytes":original.len()}));
            } else if let Some((offset, max)) = page {
                if !original.is_char_boundary(offset) {
                    return Err(format!("offset_bytes must be a UTF-8 boundary in 0..={}; use a returned offset_bytes or next_offset_bytes.", original.len()));
                }
                // Page the exact source searched, not the pretty-printed JSON of a full read.
                let end = original.floor_char_boundary(offset.saturating_add(max));
                found.push(json!({"seq":seq,"kind":kind,"excerpt":&original[offset..end],
                    "offset_bytes":offset,"total_bytes":original.len(),
                    "next_offset_bytes":(end < original.len()).then_some(end)}));
            } else {
                found.push(json!({"seq":seq,"kind":kind,"original":serde_json::from_str::<Value>(&original).unwrap_or(Value::String(original))}));
            }
            if found.len() == HISTORY_MATCH_LIMIT {
                break;
            }
        }
        if let Some(seq) = seq.filter(|_| found.is_empty()) {
            return self.history_missing(seq);
        }
        let truncated = query.is_some() && scanned < candidates;
        let empty = found.is_empty();
        let mut result = json!({"records":found,"search_truncated":truncated});
        if truncated {
            result["next_before_seq"] = json!(last_seq);
        }
        if empty && !truncated {
            result["hint"] = json!(
                "No literal match on this page. Try a shorter distinctive substring, not a regex or list of terms."
            );
        }
        Ok(result)
    }

    pub(super) fn history_missing(&self, seq: u64) -> Result<Value, String> {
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
        Err(format!("History number not found in this session. {hint}"))
    }
}
