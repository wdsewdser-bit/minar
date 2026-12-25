//! Reads of one long text or tool output in pieces.

use super::*;
use rusqlite::OptionalExtension;

/// The most of a text that one reply has: characters of a message, bytes of a tool output.
const PIECE: usize = 32 * 1024;
/// A longer text is not kept for the next piece.
const KEPT_BYTES: usize = 16 * 1024 * 1024;

#[derive(PartialEq)]
enum Source {
    Message { id: String, field: String },
    Tool { seq: u64 },
}

/// Where a client that reads a text in pieces goes on. With it the next piece needs neither the event nor a count of the
/// characters from the start. Only the last read is kept.
pub(super) struct ContentCursor {
    pub(super) sid: String,
    source: Source,
    event_id: String,
    /// The last number of the session when the text was read. A later event can change how a message is shown. The
    /// output of a tool stays as it is, so there it is None.
    last_seq: Option<u64>,
    /// The position for the client, in the unit of the source.
    offset: u64,
    byte: usize,
    text: String,
}

fn number(params: &Value, name: &str) -> Result<Option<u64>> {
    params.get(name).map(|value| value.as_u64().ok_or_else(Error::invalid)).transpose()
}

impl Dispatcher {
    /// A piece of the text or the reasoning of a message. Offsets are characters.
    pub fn message_content(&self, params: Value) -> Result<Value> {
        let sid = params["session_id"].as_str().ok_or_else(Error::invalid)?;
        let id = params["message_id"].as_str().ok_or_else(Error::invalid)?;
        let offset = number(&params, "offset")?.unwrap_or(0);
        let limit = number(&params, "limit")?.map_or(PIECE, |limit| limit.clamp(1, PIECE as u64) as usize);
        let field = match params.get("field") {
            None => "text",
            Some(value) => value.as_str().filter(|f| matches!(*f, "text" | "reasoning")).ok_or_else(Error::invalid)?,
        };
        let source = Source::Message { id: id.to_owned(), field: field.to_owned() };
        let cursor = match self.kept_content(sid, &source, offset)? {
            Some(cursor) => cursor,
            None => self.load_message_content(sid, id, field, source, offset)?,
        };
        let rest = &cursor.text[cursor.byte..];
        let end = rest.char_indices().nth(limit).map_or(cursor.text.len(), |(end, _)| cursor.byte + end);
        Ok(self.content_piece(cursor, end, offset + limit as u64))
    }

    fn load_message_content(
        &self,
        sid: &str,
        id: &str,
        field: &str,
        source: Source,
        offset: u64,
    ) -> Result<ContentCursor> {
        let stored: Option<(String, u64, String, u64)> = self.store.read_with(|c| {
            // The clean-up of duplicates renamed messages in their events. A client can still have the old id.
            let renamed: Option<String> = c
                .prepare_cached("SELECT canonical_id FROM message_alias WHERE duplicate_id=?1 AND session_id=?2")?
                .query_row((id, sid), |row| row.get(0))
                .optional()?;
            let mut statement = c.prepare_cached(
                "SELECT payload_json,seq,event_id,(SELECT last_seq FROM stream WHERE id=?1) FROM event
                 WHERE stream_id=?1 AND type IN ('message.finalized','input.enqueued')
                     AND json_extract(payload_json,'$.message_id')=?2
                 ORDER BY gseq DESC LIMIT 1",
            )?;
            let row = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?));
            Ok(statement.query_row((sid, renamed.as_deref().unwrap_or(id)), row).optional()?)
        })?;
        let (payload, seq, event_id, last_seq) = stored.ok_or_else(Error::not_found)?;
        let mut data: Value = serde_json::from_str(&payload)?;
        if data.get("input_id").is_some() && !data["role"].is_string() {
            data["role"] = json!("user");
        }
        let mut event = json!({"type":"message.finalized","stream_id":sid,"seq":seq.to_string(),"data":data});
        self.project_event(&mut event)?;
        let Value::String(text) = event["data"][field].take() else {
            return Err(Error::not_found());
        };
        let byte = match offset.checked_sub(1) {
            None => 0,
            Some(before) => {
                let before = usize::try_from(before).map_err(|_| Error::invalid())?;
                text.char_indices().nth(before).map(|(at, c)| at + c.len_utf8()).ok_or_else(Error::invalid)?
            }
        };
        Ok(ContentCursor { sid: sid.to_owned(), source, event_id, last_seq: Some(last_seq), offset, byte, text })
    }

    /// A piece of what a tool returned, as the text of a JSON object. Offsets are bytes at the start of a character.
    pub fn tool_content(&self, params: Value) -> Result<Value> {
        let sid = params["session_id"]
            .as_str()
            .filter(|sid| !sid.is_empty() && *sid != "global")
            .ok_or_else(Error::invalid)?;
        let seq = decimal(params["seq"].as_str().ok_or_else(Error::invalid)?)?;
        let offset = number(&params, "offset")?.unwrap_or(0);
        let source = Source::Tool { seq };
        let cursor = match self.kept_content(sid, &source, offset)? {
            Some(cursor) => cursor,
            None => self.load_tool_content(sid, seq, source, offset)?,
        };
        let end = cursor.text.floor_char_boundary(cursor.byte.saturating_add(PIECE));
        Ok(self.content_piece(cursor, end, end as u64))
    }

    fn load_tool_content(&self, sid: &str, seq: u64, source: Source, offset: u64) -> Result<ContentCursor> {
        let stored: Option<(String, String)> = self.store.read_with(|c| {
            let mut statement = c.prepare_cached(
                "SELECT payload_json,event_id FROM event WHERE stream_id=?1 AND seq=?2 AND type='tool.state'",
            )?;
            Ok(statement.query_row((sid, seq), |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
        })?;
        let (payload, event_id) = stored.ok_or_else(Error::not_found)?;
        let mut data: serde_json::Map<String, Value> = serde_json::from_str(&payload)?;
        data.retain(|name, _| matches!(name.as_str(), "output" | "display" | "error"));
        let text = serde_json::to_string(&data)?;
        let byte = usize::try_from(offset).map_err(|_| Error::invalid())?;
        if !text.is_char_boundary(byte) {
            return Err(Error::invalid());
        }
        Ok(ContentCursor { sid: sid.to_owned(), source, event_id, last_seq: None, offset, byte, text })
    }

    /// The text from the last read, if this read goes on where that one stopped and nothing changed since.
    fn kept_content(&self, sid: &str, source: &Source, offset: u64) -> Result<Option<ContentCursor>> {
        let kept = self
            .content_cursor
            .lock()
            .expect("content cursor")
            .take_if(|kept| kept.sid == sid && kept.source == *source && kept.offset == offset);
        let Some(kept) = kept else { return Ok(None) };
        let current: bool = self.store.read_with(|c| {
            let mut statement = c.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM event e JOIN stream s ON s.id=e.stream_id
                 WHERE e.event_id=?1 AND e.stream_id=?2 AND s.last_seq=COALESCE(?3,s.last_seq))",
            )?;
            Ok(statement.query_row((&kept.event_id, sid, kept.last_seq), |row| row.get(0))?)
        })?;
        Ok(current.then_some(kept))
    }

    /// The piece up to the byte `end`, where the client goes on at `next`.
    fn content_piece(&self, mut cursor: ContentCursor, end: usize, next: u64) -> Value {
        let text = &cursor.text[cursor.byte..end];
        if end == cursor.text.len() {
            return json!({"text": text, "next_offset": null});
        }
        let piece = json!({"text": text, "next_offset": next});
        if cursor.text.capacity() <= KEPT_BYTES {
            (cursor.byte, cursor.offset) = (end, next);
            *self.content_cursor.lock().expect("content cursor") = Some(cursor);
        }
        piece
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_store::StoreConfig;

    #[test]
    fn a_tool_output_is_read_on_from_the_kept_text_until_its_event_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(StoreConfig::new(dir.path())).unwrap();
        let add = |id: &'static str, payload: Value| {
            let write = move |tx: &rusqlite::Transaction<'_>| {
                tx.execute("INSERT OR IGNORE INTO stream(id,kind,last_seq) VALUES ('s','session',0)", [])?;
                let kind = "tool.state";
                let payload = &payload;
                append_in_tx(
                    tx,
                    &NewEvent {
                        event_id: id,
                        stream_id: "s",
                        kind,
                        at_ms: 1,
                        operation_id: None,
                        run_id: None,
                        payload,
                    },
                )
            };
            store.write_with(move |tx, _| write(tx)).unwrap();
        };
        let output = "输出 é ".repeat(9000);
        add("first", json!({"name": "bash", "output": output, "error": null}));
        let dispatcher = Dispatcher::new(store.clone()).unwrap();
        let read = |offset: u64| dispatcher.tool_content(json!({"session_id": "s", "seq": "1", "offset": offset}));
        let kept = || dispatcher.content_cursor.lock().unwrap().is_some();

        let mut later = ["second", "third", "fourth", "fifth"].into_iter();
        let (mut text, mut next) = (String::new(), Some(0));
        while let Some(offset) = next {
            let piece = read(offset).unwrap();
            text.push_str(piece["text"].as_str().unwrap());
            next = piece["next_offset"].as_u64();
            assert_eq!(kept(), next.is_some());
            // The session goes on while the user reads.
            add(later.next().unwrap(), json!({}));
        }
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), json!({"output": output, "error": null}));

        let next = read(0).unwrap()["next_offset"].as_u64().unwrap();
        assert!(read(next + 1).is_err(), "inside of a character");
        store.write_with(|tx, _| Ok(tx.execute("DELETE FROM event WHERE event_id='first'", [])?)).unwrap();
        assert!(read(next).is_err() && !kept());
    }
}
