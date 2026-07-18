/// Maximum buffer size for the SSE parser (1MB).
const MAX_BUFFER_SIZE: usize = 1_000_000;

/// A simple SSE parser that buffers chunks and yields complete `data:` lines.
pub struct SseParser {
    buffer: String,
}

impl SseParser {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
        }
    }

    /// Feed a chunk of bytes and yield complete SSE data lines.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let decoded = String::from_utf8_lossy(chunk);
        self.buffer.push_str(&decoded);

        // Enforce max buffer size — truncate oldest data if exceeded
        if self.buffer.len() > MAX_BUFFER_SIZE {
            if let Some(pos) = self.buffer[..MAX_BUFFER_SIZE].rfind("\n\n") {
                self.buffer = self.buffer[pos + 2..].to_string();
            } else {
                self.buffer = self.buffer[self.buffer.len() - MAX_BUFFER_SIZE..].to_string();
            }
        }

        let mut results = Vec::new();
        loop {
            if let Some(pos) = self.buffer.find("\n\n") {
                let block = self.buffer[..pos].to_string();
                self.buffer = self.buffer[pos + 2..].to_string();

                for line in block.lines() {
                    if let Some(data) = line.strip_prefix("data: ") {
                        let trimmed = data.trim();
                        if !trimmed.is_empty() {
                            results.push(trimmed.to_string());
                        }
                    }
                }
            } else {
                break;
            }
        }
        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_feed() {
        let mut parser = SseParser::new();
        let results = parser.feed(b"");
        assert!(results.is_empty());
    }

    #[test]
    fn test_single_event() {
        let mut parser = SseParser::new();
        let mut results = parser.feed(b"data: hello\n\n");
        assert_eq!(results.len(), 1);
        assert_eq!(results.pop().unwrap(), "hello");
    }

    #[test]
    fn test_multiple_events() {
        let mut parser = SseParser::new();
        let results = parser.feed(b"data: first\n\ndata: second\n\n");
        assert_eq!(results, vec!["first", "second"]);
    }

    #[test]
    fn test_chunked_feed() {
        let mut parser = SseParser::new();
        let r1 = parser.feed(b"data: hel");
        assert!(r1.is_empty());
        let r2 = parser.feed(b"lo\n\n");
        assert_eq!(r2, vec!["hello"]);
    }

    #[test]
    fn test_skip_non_data_lines() {
        let mut parser = SseParser::new();
        let results = parser.feed(b"event: test\ndata: hello\n\n");
        assert_eq!(results, vec!["hello"]);
    }

    #[test]
    fn test_done_sentinel() {
        let mut parser = SseParser::new();
        let results = parser.feed(b"data: [DONE]\n\n");
        assert_eq!(results, vec!["[DONE]"]);
    }
}
