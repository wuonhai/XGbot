//! Incremental UTF-8 Server-Sent Events decoder matching `pi-mono/packages/ai/src/utils/sse.ts`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSentEvent {
    pub event: Option<String>,
    pub data: String,
    pub raw: Vec<String>,
}

/// Decodes server-sent events incrementally from a UTF-8 byte stream.
#[derive(Debug, Default)]
pub struct SseDecoder {
    utf8_pending: Vec<u8>,
    pending_line: String,
    skip_leading_lf: bool,
    event: Option<String>,
    data: Vec<String>,
    raw: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<ServerSentEvent> {
        let text = self.decode_utf8_chunk(bytes, false);
        self.decode_text(&text)
    }

    pub fn end(&mut self) -> Vec<ServerSentEvent> {
        let tail = self.decode_utf8_chunk(&[], true);
        let mut events = self.decode_text(&tail);
        if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            if let Some(ev) = self.decode_line(line) {
                events.push(ev);
            }
        }
        self.skip_leading_lf = false;
        if let Some(last) = self.flush() {
            events.push(last);
        }
        events
    }

    fn decode_utf8_chunk(&mut self, bytes: &[u8], flush: bool) -> String {
        if self.utf8_pending.is_empty() && !flush {
            if let Ok(s) = std::str::from_utf8(bytes) {
                return s.to_string();
            }
        }
        self.utf8_pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.utf8_pending) {
                Ok(s) => {
                    out.push_str(s);
                    self.utf8_pending.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = std::str::from_utf8(&self.utf8_pending[..valid_up_to])
                            .expect("valid UTF-8 prefix");
                        out.push_str(valid);
                    }
                    if let Some(err_len) = err.error_len() {
                        out.push('\u{FFFD}');
                        self.utf8_pending.drain(..valid_up_to + err_len);
                    } else if flush {
                        out.push('\u{FFFD}');
                        self.utf8_pending.clear();
                        break;
                    } else {
                        self.utf8_pending.drain(..valid_up_to);
                        break;
                    }
                }
            }
        }
        out
    }

    fn decode_text(&mut self, text: &str) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        let bytes = text.as_bytes();
        let mut start = if self.skip_leading_lf && bytes.first() == Some(&b'\n') {
            1
        } else {
            0
        };
        if !bytes.is_empty() {
            self.skip_leading_lf = false;
        }

        let mut i = start;
        while i < bytes.len() {
            let b = bytes[i];
            if b != b'\r' && b != b'\n' {
                i += 1;
                continue;
            }
            let mut line = std::mem::take(&mut self.pending_line);
            line.push_str(&text[start..i]);
            if let Some(ev) = self.decode_line(line) {
                events.push(ev);
            }
            if b == b'\r' {
                if i + 1 == bytes.len() {
                    self.skip_leading_lf = true;
                } else if bytes[i + 1] == b'\n' {
                    i += 1;
                }
            }
            i += 1;
            start = i;
        }

        if start < bytes.len() {
            self.pending_line.push_str(&text[start..]);
        }
        events
    }

    fn decode_line(&mut self, line: String) -> Option<ServerSentEvent> {
        if line.is_empty() {
            return self.flush();
        }
        self.raw.push(line.clone());
        if line.starts_with(':') {
            return None;
        }
        let (field, mut value) = match line.find(':') {
            Some(colon) => (&line[..colon], &line[colon + 1..]),
            None => (line.as_str(), ""),
        };
        if let Some(stripped) = value.strip_prefix(' ') {
            value = stripped;
        }
        match field {
            "event" => {
                self.event = if value.is_empty() {
                    None
                } else {
                    Some(value.to_string())
                };
            }
            "data" => {
                self.data.push(value.to_string());
            }
            _ => {}
        }
        None
    }

    fn flush(&mut self) -> Option<ServerSentEvent> {
        let has_event = self.event.as_deref().is_some_and(|e| !e.is_empty());
        if !has_event && self.data.is_empty() {
            self.event = None;
            self.raw.clear();
            return None;
        }
        let event = ServerSentEvent {
            event: self.event.take(),
            data: self.data.join("\n"),
            raw: std::mem::take(&mut self.raw),
        };
        self.data.clear();
        Some(event)
    }
}
