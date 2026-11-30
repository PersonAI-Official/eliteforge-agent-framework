//! Minimal SSE parser handling `data:` frames and `:` heartbeat comments.
use reqwest::Response;

#[derive(Debug, Clone)]
pub(crate) struct SseEvent {
    #[allow(dead_code)]
    pub event: Option<String>,
    pub data: String,
}

pub(crate) struct SseStream {
    response: Response,
    buffer: Vec<u8>,
    event_type: Option<String>,
    data_lines: Vec<String>,
    eof: bool,
}

impl SseStream {
    pub fn new(response: Response) -> Self {
        Self {
            response,
            buffer: Vec::new(),
            event_type: None,
            data_lines: Vec::new(),
            eof: false,
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<SseEvent>, String> {
        loop {
            if let Some(line_bytes) = self.take_line() {
                let line = String::from_utf8_lossy(&line_bytes);
                let line = line.strip_suffix('\r').unwrap_or(&line);
                if let Some(event) = self.consume_line(line) {
                    return Ok(Some(event));
                }
                continue;
            }

            if self.eof {
                if !self.buffer.is_empty() {
                    let remaining = std::mem::take(&mut self.buffer);
                    let line = String::from_utf8_lossy(&remaining);
                    let line = line.strip_suffix('\r').unwrap_or(&line);
                    if let Some(event) = self.consume_line(line) {
                        return Ok(Some(event));
                    }
                }
                if !self.data_lines.is_empty() {
                    return Ok(Some(self.flush_event()));
                }
                return Ok(None);
            }

            match self.response.chunk().await {
                Ok(Some(chunk)) => {
                    self.buffer.extend_from_slice(&chunk);
                }
                Ok(None) => {
                    self.eof = true;
                }
                Err(error) => {
                    return Err(format!("SSE stream read failed: {error}"));
                }
            }
        }
    }

    fn take_line(&mut self) -> Option<Vec<u8>> {
        let pos = self.buffer.iter().position(|&b| b == b'\n')?;
        let line = self.buffer[..pos].to_vec();
        self.buffer.drain(..=pos);
        Some(line)
    }

    fn consume_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            if self.data_lines.is_empty() {
                self.event_type = None;
                return None;
            }
            return Some(self.flush_event());
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, rest)) => (field, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };
        match field {
            "data" => self.data_lines.push(value.to_owned()),
            "event" => self.event_type = Some(value.trim().to_owned()),
            _ => {}
        }
        None
    }

    fn flush_event(&mut self) -> SseEvent {
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        SseEvent {
            event: self.event_type.take(),
            data,
        }
    }
}
