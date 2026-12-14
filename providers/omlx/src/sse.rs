//! Incremental Server-Sent Events decoder.
//!
//! Bytes arrive in arbitrary slices (a JSON payload can be split in the middle),
//! so events are only emitted once their terminating blank line has arrived.

#[derive(Default)]
pub struct Decoder {
    buffer: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    /// Feed raw bytes, returning the payload of every complete event.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some((index, separator_len)) = find_separator(&self.buffer) {
            let frame: Vec<u8> = self.buffer.drain(..index + separator_len).collect();
            let text = String::from_utf8_lossy(&frame[..index]).to_string();
            if let Some(payload) = event_data(&text) {
                events.push(payload);
            }
        }
        events
    }

    /// Remaining bytes that never formed a complete event.
    #[cfg(test)]
    pub fn pending(&self) -> &[u8] {
        &self.buffer
    }
}

fn find_separator(buffer: &[u8]) -> Option<(usize, usize)> {
    let double_newline = find(buffer, b"\n\n").map(|index| (index, 2usize));
    let crlf_newline = find(buffer, b"\r\n\r\n").map(|index| (index, 4usize));
    match (double_newline, crlf_newline) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|&index| &haystack[index..index + needle.len()] == needle)
}

fn event_data(frame: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for line in frame.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            parts.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_complete_events_only() {
        let mut decoder = Decoder::new();
        assert!(decoder.push(b"data: {\"a\":1}\n").is_empty());
        assert_eq!(decoder.push(b"\n"), vec!["{\"a\":1}".to_string()]);
        assert!(decoder.push(b"data: par").is_empty());
        assert_eq!(decoder.push(b"tial\n\n"), vec!["partial".to_string()]);
    }

    #[test]
    fn handles_crlf_framing() {
        let mut decoder = Decoder::new();
        let events = decoder.push(b"data: one\r\n\r\ndata: two\r\n\r\n");
        assert_eq!(events, vec!["one".to_string(), "two".to_string()]);
    }

    #[test]
    fn emits_done_sentinel() {
        let mut decoder = Decoder::new();
        assert_eq!(
            decoder.push(b"data: [DONE]\n\n"),
            vec!["[DONE]".to_string()]
        );
    }

    #[test]
    fn joins_multiline_data_and_ignores_comments() {
        let mut decoder = Decoder::new();
        let events = decoder.push(b": keepalive\n\ndata: a\ndata: b\n\n");
        assert_eq!(events, vec!["a\nb".to_string()]);
    }

    #[test]
    fn keeps_incomplete_tail_buffered() {
        let mut decoder = Decoder::new();
        let events = decoder.push(b"data: tail\n");
        assert!(events.is_empty());
        assert_eq!(decoder.pending(), b"data: tail\n");
    }
}
