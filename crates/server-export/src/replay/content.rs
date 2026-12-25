//! Reads of one long text or tool output in pieces.

use super::*;

// A single bounded sequential read. Offsets on the wire remain Unicode
// scalar counts, while the next page starts at an already known byte boundary.
pub(super) struct ContentCursor {
    pub(super) sid: String,
    id: String,
    field: String,
    event_id: String,
    last_seq: u64,
    offset: u64,
    byte: usize,
    text: String,
}

impl Dispatcher {
    /// UTF-8 字符分页正文读取；帧大小独立于原始正文大小 / Character-paged reads keep frames bounded independently of body size.
    pub fn message_content(&self, params: Value) -> Result<Value> {
        let sid = params["session_id"].as_str().ok_or_else(Error::invalid)?;
        let id = params["message_id"].as_str().ok_or_else(Error::invalid)?;
        let offset = params.get("offset").map(|v| v.as_u64().ok_or_else(Error::invalid)).transpose()?.unwrap_or(0);
        let limit = params
            .get("limit")
            .map(|v| v.as_u64().ok_or_else(Error::invalid))
            .transpose()?
            .unwrap_or(32768)
            .clamp(1, 32768);
        let field = match params.get("field") {
            None => "text",
            Some(value) => value.as_str().filter(|f| matches!(*f, "text" | "reasoning")).ok_or_else(Error::invalid)?,
        };
        let cached = self
            .content_cursor
            .lock()
            .expect("content cursor")
            .take_if(|c| c.sid == sid && c.id == id && c.field == field && c.offset == offset);
        if let Some(cursor) = cached {
            // Never serve after removal/replacement. Any new event on this
            // stream also invalidates display metadata (e.g. accepted input).
            let current: bool = self.store.read_with(|c| {
                Ok(c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM event e JOIN stream s ON s.id=e.stream_id
                 WHERE e.event_id=?1 AND e.stream_id=?2 AND s.last_seq=?3)",
                    (&cursor.event_id, sid, cursor.last_seq),
                    |r| r.get(0),
                )?)
            })?;
            if current {
                return Ok(self.content_page(cursor, limit as usize));
            }
        }
        let raw: Option<(String,u64,String,u64)> = self.store.read_with(|c| {
            // 去重清理把重复消息的事件改写成了规范 id；客户端旧缓存里可能还拿着重复 id / Cleanup rewrote duplicates to the canonical id; stale client caches may still hold the duplicate.
            let canonical: Option<String> = {
                let mut q = c.prepare("SELECT canonical_id FROM message_alias WHERE duplicate_id=?1 AND session_id=?2")?;
                let mut rows = q.query((id,sid))?;
                if let Some(row) = rows.next()? { Some(row.get(0)?) } else { None }
            };
            let id = canonical.as_deref().unwrap_or(id);
            let mut q = c.prepare("SELECT payload_json,seq,event_id,(SELECT last_seq FROM stream WHERE id=?1) FROM event WHERE stream_id=?1 AND type IN ('message.finalized','input.enqueued') AND json_extract(payload_json,'$.message_id')=?2 ORDER BY gseq DESC LIMIT 1")?;
            let mut rows = q.query((sid,id))?;
            Ok(if let Some(row) = rows.next()? { Some((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)) } else { None })
        })?;
        let (raw, seq, event_id, last_seq) = raw.ok_or_else(Error::not_found)?;
        let mut data: Value = serde_json::from_str(&raw)?;
        if data.get("input_id").is_some() && !data["role"].is_string() {
            data["role"] = json!("user");
        }
        let mut event = json!({"type":"message.finalized","stream_id":sid,"seq":seq.to_string(),"data":data});
        self.project_event(&mut event)?;
        let Value::String(text) = event["data"].get_mut(field).map(Value::take).unwrap_or_default() else {
            return Err(Error::not_found());
        };
        let byte = if offset == 0 {
            0
        } else {
            let previous = usize::try_from(offset - 1).map_err(|_| Error::invalid())?;
            text.char_indices().nth(previous).map(|(i, c)| i + c.len_utf8()).ok_or_else(Error::invalid)?
        };
        Ok(self.content_page(
            ContentCursor {
                sid: sid.to_owned(),
                id: id.to_owned(),
                field: field.to_owned(),
                event_id,
                last_seq,
                offset,
                byte,
                text,
            },
            limit as usize,
        ))
    }

    pub(super) fn content_page(&self, mut cursor: ContentCursor, limit: usize) -> Value {
        let tail = &cursor.text[cursor.byte..];
        let Some((n, _)) = tail.char_indices().nth(limit) else {
            return json!({"text":tail,"next_offset":null});
        };
        let page = json!({"text":&tail[..n],"next_offset":cursor.offset+limit as u64});
        if cursor.text.capacity() <= 16 * 1024 * 1024 && cursor.sid.len() + cursor.id.len() <= 1024 {
            cursor.byte += n;
            cursor.offset += limit as u64;
            *self.content_cursor.lock().expect("content cursor") = Some(cursor);
        }
        page
    }

    pub fn tool_content(&self, params: Value) -> Result<Value> {
        let session = params["session_id"]
            .as_str()
            .filter(|sid| !sid.is_empty() && *sid != "global")
            .ok_or_else(Error::invalid)?;
        let seq = decimal(params["seq"].as_str().ok_or_else(Error::invalid)?)?;
        let offset = params.get("offset").map(|v| v.as_u64().ok_or_else(Error::invalid)).transpose()?.unwrap_or(0);
        let raw = self
            .store
            .read_with(|c| {
                let mut q = c.prepare_cached(
                    "SELECT payload_json FROM event WHERE stream_id=?1 AND seq=?2 AND type='tool.state'",
                )?;
                let mut rows = q.query((session, seq))?;
                Ok(rows.next()?.map(|r| r.get::<_, String>(0)).transpose()?)
            })?
            .ok_or_else(Error::not_found)?;
        let mut data: Value = serde_json::from_str(&raw)?;
        let data = data.as_object_mut().ok_or_else(Error::not_found)?;
        let mut fields = serde_json::Map::new();
        for name in ["output", "display", "error"] {
            if let Some(value) = data.remove(name) {
                fields.insert(name.into(), value);
            }
        }
        let text = serde_json::to_string(&fields)?;
        // Byte offsets at UTF-8 boundaries avoid rescanning from the beginning on each page.
        let offset = usize::try_from(offset).map_err(|_| Error::invalid())?;
        if !text.is_char_boundary(offset) {
            return Err(Error::invalid());
        }
        let mut end = text.len().min(offset.saturating_add(32768));
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(json!({"text": &text[offset..end], "next_offset": (end < text.len()).then_some(end)}))
    }
}
