//! Splits the bytes of an answer into SSE events.

use harness_types::ProviderError;

/// Single decoded SSE event frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
    pub retry_ms: Option<u64>,
}

#[derive(Clone, Debug, Default)]
struct SseFrameState {
    event_type: Option<String>,
    data_lines: Vec<String>,
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
}

/// SSE parser for bytes: joins UTF-8 characters and lines (LF or CRLF) that are split across chunks.
/// Byte-level streaming SSE parser: losslessly reassembles split multi-byte UTF-8 and chunked JSON.
#[derive(Clone, Debug, Default)]
pub struct SseParser {
    byte_buf: Vec<u8>,
    /// Bytes at the start of the buffer known to have no line break: a long line in many pieces is not searched again.
    /// Leading bytes of the buffer known to hold no newline, so a long line that arrives in
    /// pieces is not searched from its start on every push.
    scanned: usize,
    bom_checked: bool,
    state: SseFrameState,
}

impl SseParser {
    /// Create a new SSE parser.
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes the next bytes and returns the events that are complete now.
    /// Push a raw byte chunk and return all completely terminated SSE events.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        if !chunk.is_empty() {
            self.byte_buf.extend_from_slice(chunk);
        }

        if !self.bom_checked {
            const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
            if self.byte_buf.len() >= 3 {
                if self.byte_buf.starts_with(&BOM) {
                    self.byte_buf.drain(..3);
                }
                self.bom_checked = true;
            } else if !self.byte_buf.is_empty() && !BOM.starts_with(&self.byte_buf) {
                self.bom_checked = true;
            } else {
                return Ok(Vec::new());
            }
        }

        let mut out = Vec::new();
        let mut cursor = 0usize;
        let mut search_from = self.scanned;

        while let Some(rel_nl) = self.byte_buf[search_from..].iter().position(|&b| b == b'\n') {
            let line_end = search_from + rel_nl;
            let mut line_bytes = &self.byte_buf[cursor..line_end];
            if line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            let line = std::str::from_utf8(line_bytes).map_err(|err| ProviderError::Protocol {
                message: format!("invalid UTF-8 sequence in SSE stream: {err}"),
            })?;
            if let Some(ev) = self.state.process_line(line) {
                out.push(ev);
            }
            cursor = line_end + 1;
            search_from = cursor;
        }

        if cursor > 0 {
            self.byte_buf.drain(..cursor);
        }
        self.scanned = self.byte_buf.len();

        Ok(out)
    }

    /// At the end of the stream: returns a complete last frame that lacks its blank line and ignores a cut-off character.
    /// Finalize at stream EOF: flush a complete trailing frame missing its final blank line, while
    /// safely discarding truncated invalid UTF-8 bytes without panicking.
    pub fn finish(&mut self) -> Result<Vec<SseEvent>, ProviderError> {
        let mut out = Vec::new();
        if !self.byte_buf.is_empty() {
            let mut line_bytes = self.byte_buf.as_slice();
            if line_bytes.last() == Some(&b'\r') {
                line_bytes = &line_bytes[..line_bytes.len() - 1];
            }
            if let Ok(line) = std::str::from_utf8(line_bytes) {
                if let Some(ev) = self.state.process_line(line) {
                    out.push(ev);
                }
            }
        }
        if let Some(ev) = self.state.dispatch_event() {
            out.push(ev);
        }
        self.byte_buf.clear();
        self.scanned = 0;
        self.state.data_lines.clear();
        self.state.event_type = None;
        Ok(out)
    }
}

impl SseFrameState {
    fn process_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch_event();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => {
                self.event_type = Some(value.to_owned());
            }
            "data" => {
                self.data_lines.push(value.to_owned());
            }
            "id" => {
                if !value.contains('\0') {
                    self.last_event_id = Some(value.to_owned());
                }
            }
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                if let Ok(ms) = value.parse::<u64>() {
                    self.retry_ms = Some(ms);
                }
            }
            _ => {}
        }
        None
    }

    fn dispatch_event(&mut self) -> Option<SseEvent> {
        let event = self.event_type.take();
        if self.data_lines.is_empty() {
            return None;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        Some(SseEvent { event, data, id: self.last_event_id.clone(), retry_ms: self.retry_ms })
    }
}
